use std::collections::{BTreeSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aria_platform::app_audio::{self, App, AppAudio, Changes, Waker};
use aria_platform::{call_site, power, system_audio};
use aria_primitives::error_chain;
use aria_settings::{CallAlertSettings, SettingsStore, StoreError};
use aria_voice::system_transcription::{
    self as voice, AlertedCall, CallAlert, CaptureEnd, RecordedLength, SeenCalls, StopReason,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::super::tasks::Supervised;
use super::events::{SessionEvent, SessionEventEmitter};
use super::flow::FlowControl;

/// How many alerts can still be turned off after they are gone.
const MAX_SENT: usize = 64;

pub(super) struct CallAlerts {
    /// Held from reading the apps to announcing the alert, so an older reading
    /// never comes after a newer one.
    decision: Mutex<voice::CallAlerts>,
    /// Apart from `decision`, so a status never waits for Core Audio.
    announced: Mutex<Announced>,
    sessions: Mutex<Vec<Session>>,
    /// The IDs of the apps turned off whose choice the settings file can't
    /// hold.
    turned_off: Mutex<BTreeSet<String>>,
    site_due: Mutex<Option<Instant>>,
    site_due_changed: Condvar,
    is_stopping: AtomicBool,
    settings: watch::Receiver<CallAlertSettings>,
    waker: Waker,
    events: SessionEventEmitter,
}

#[derive(Default)]
struct Announced {
    now: Option<CallAlert>,
    /// Each alert's ID with its app's ID, oldest first.
    sent: VecDeque<(u32, String)>,
}

pub(super) struct Session {
    pub(super) capture_end: CaptureEnd,
    pub(super) length: RecordedLength,
    pub(super) flow: FlowControl,
}

impl Session {
    fn answer(&self, decision: &mut voice::CallAlerts) {
        if !self.length.has_audio() {
            return;
        }
        if self.flow.end() == Some(StopReason::CallEnded) {
            let ended = self.flow.call();
            decision.answer(|app| ended.as_ref().is_some_and(|ended| ended.id == app));
        } else {
            decision.answer(|_| true);
        }
    }
}

impl CallAlerts {
    pub(super) fn new(
        settings: watch::Receiver<CallAlertSettings>,
        waker: Waker,
        events: SessionEventEmitter,
    ) -> Self {
        // Random, so an ID from an earlier daemon names no call of this one.
        let first_id = RandomState::new().hash_one(0) as u32;
        Self {
            decision: Mutex::new(voice::CallAlerts::new(first_id)),
            announced: Mutex::default(),
            sessions: Mutex::default(),
            turned_off: Mutex::default(),
            site_due: Mutex::default(),
            site_due_changed: Condvar::new(),
            is_stopping: AtomicBool::new(false),
            settings,
            waker,
            events,
        }
    }

    pub(super) fn current(&self) -> Option<CallAlert> {
        lock(&self.announced).now.clone()
    }

    pub(super) fn includes(&self, app: &str) -> bool {
        let settings = self.settings.borrow();
        settings.includes(app)
            && (settings.choice_for(app).is_some() || !lock(&self.turned_off).contains(app))
    }

    pub(super) fn session_began(&self, session: Session) {
        let mut sessions = lock(&self.sessions);
        if self.is_stopping.load(Ordering::Acquire) {
            return;
        }
        sessions.push(session);
        drop(sessions);
        self.wake();
    }

    pub(super) fn wake(&self) {
        self.waker.wake();
    }

    pub(super) fn stop(&self) {
        self.is_stopping.store(true, Ordering::Release);
        lock(&self.sessions).clear();
        self.set_site_due(None);
        self.wake();
    }

    pub(super) fn settings_follower(&self) -> CallAlertFollower {
        CallAlertFollower {
            settings: self.settings.clone(),
            waker: self.waker.clone(),
        }
    }

    /// Returns whether the choice is stored, or `None` for an unknown alert.
    pub(super) fn turn_off(
        &self,
        id: u32,
        settings: &SettingsStore,
    ) -> Result<Option<bool>, StoreError> {
        let Some(app) = lock(&self.announced).app_of(id) else {
            return Ok(None);
        };
        let is_stored = settings.turn_off_call_alerts(&app)?;
        if !is_stored {
            lock(&self.turned_off).insert(app.clone());
        }
        // Waits for a look under way, which could still announce this app.
        let _decision = lock(&self.decision);
        if self.current().is_some_and(|alert| alert.app.id == app) {
            self.announce(None);
        }
        self.wake();
        Ok(Some(is_stored))
    }

    /// The call with this alert ID, unless it is known to be over.
    pub(super) fn call(
        &self,
        id: u32,
        now: Instant,
        asleep: Duration,
        in_use: impl FnOnce() -> Result<Vec<AppAudio>, system_audio::Error>,
    ) -> Option<AlertedCall> {
        if let Err(error) = self.look(now, asleep, in_use) {
            tracing::warn!(error = %error_chain(&error), "can't tell whether a call is still on");
        }
        // The look may have changed when the watching thread is due.
        self.wake();
        lock(&self.decision).call(id, now)
    }

    pub(super) fn seen(&self, now: Instant) -> SeenCalls {
        lock(&self.decision).seen(now, |app| self.includes(app))
    }

    /// For a session, whose call may be one that alerts know nothing of.
    pub(super) fn find_site(
        &self,
        app: &App,
        read: impl FnOnce(&App) -> Option<&'static str>,
    ) -> Option<Arc<str>> {
        let site = read(app)?;
        Some(lock(&self.decision).name_call_in(app, site))
    }

    /// An app that hangs can hold `read` up, so nothing may wait for this.
    fn name_calls(&self, read: impl Fn(&App) -> Option<&'static str>) {
        while self.wait_for_site_due() {
            if self.read_site(Instant::now(), &read) {
                self.wake();
            }
        }
    }

    /// Returns `false` once the alerts stop.
    fn wait_for_site_due(&self) -> bool {
        let mut due = lock(&self.site_due);
        while !self.is_stopping.load(Ordering::Acquire) {
            let wait = due.map(|at| at.saturating_duration_since(Instant::now()));
            due = match wait {
                Some(Duration::ZERO) => {
                    *due = None;
                    return true;
                }
                Some(wait) => {
                    let waited = self.site_due_changed.wait_timeout(due, wait);
                    waited.unwrap_or_else(PoisonError::into_inner).0
                }
                None => {
                    let waited = self.site_due_changed.wait(due);
                    waited.unwrap_or_else(PoisonError::into_inner)
                }
            };
        }
        false
    }

    /// Returns `false` when nothing may be read now.
    fn read_site(&self, now: Instant, read: impl Fn(&App) -> Option<&'static str>) -> bool {
        let due = lock(&self.decision).look_for_site(now, |app| self.includes(app));
        let Some((call, app)) = due else {
            return false;
        };
        let site = read(&app);
        lock(&self.decision).found_site(call, Instant::now(), site);
        true
    }

    fn set_site_due(&self, due: Option<Instant>) {
        *lock(&self.site_due) = due;
        self.site_due_changed.notify_all();
    }

    /// Returns when to look again even if no app changes what it does.
    fn look(
        &self,
        now: Instant,
        asleep: Duration,
        in_use: impl FnOnce() -> Result<Vec<AppAudio>, system_audio::Error>,
    ) -> Result<Option<Instant>, system_audio::Error> {
        let mut decision = lock(&self.decision);
        let apps = in_use();
        let is_recording = self.settle_sessions(&mut decision);
        let apps = apps.inspect_err(|_| {
            self.announce(None);
            self.set_site_due(None);
        })?;
        decision.look(now, asleep, &apps, is_recording, |app| self.includes(app));
        self.announce(decision.alert());
        self.set_site_due(decision.site_due());
        Ok(decision.due())
    }

    /// Returns whether a session still records.
    fn settle_sessions(&self, decision: &mut voice::CallAlerts) -> bool {
        let mut sessions = lock(&self.sessions);
        sessions.retain(|session| {
            let records = !session.capture_end.has_come();
            if !records {
                session.answer(decision);
            }
            records
        });
        !sessions.is_empty()
    }

    fn forget(&self) {
        let mut decision = lock(&self.decision);
        let is_recording = self.settle_sessions(&mut decision);
        decision.forget();
        self.announce(None);
        self.set_site_due(None);
        // A recording session still needs the known apps for its own call.
        if !is_recording {
            app_audio::forget();
        }
    }

    fn announce(&self, alert: Option<&CallAlert>) {
        let mut announced = lock(&self.announced);
        if announced.now.as_ref() == alert {
            return;
        }
        announced.now = alert.cloned();
        if let Some(CallAlert { id, app, .. }) = alert
            && announced.app_of(*id).is_none()
        {
            if announced.sent.len() == MAX_SENT {
                announced.sent.pop_front();
            }
            announced.sent.push_back((*id, app.id.clone()));
        }
        self.events.emit(SessionEvent::CallAlert(alert.cloned()));
    }
}

impl Announced {
    fn app_of(&self, id: u32) -> Option<String> {
        let sent = self.sent.iter().find(|(sent, _)| *sent == id);
        sent.map(|(_, app)| app.clone())
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn spawn(
    alerts: Arc<CallAlerts>,
    mut changes: Changes,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("aria-call-alerts".into())
        .spawn(move || {
            let naming = Arc::clone(&alerts);
            let spawned = thread::Builder::new()
                .name("aria-alert-name".into())
                .spawn(move || naming.name_calls(call_site::name_of));
            if let Err(error) = spawned {
                tracing::warn!(error = %error_chain(&error), "alerts name the app of a call and not its website");
            }
            let mut was_readable = true;
            while !alerts.is_stopping.load(Ordering::Acquire) {
                let is_off = alerts.settings.borrow().is_off_everywhere();
                if is_off {
                    was_readable = true;
                    changes.stop_listening();
                    alerts.forget();
                    changes.wait(None);
                    continue;
                }
                let looked =
                    alerts.look(Instant::now(), power::time_asleep(), || changes.look());
                let due = match looked {
                    Ok(due) => {
                        was_readable = true;
                        due
                    }
                    Err(system_audio::Error::UnsupportedOs) => {
                        alerts.stop();
                        return;
                    }
                    Err(error) => {
                        if was_readable {
                            tracing::warn!(error = %error_chain(&error), "can't see which apps are in a call");
                        }
                        was_readable = false;
                        None
                    }
                };
                changes.wait(due.map(|due| due.saturating_duration_since(Instant::now())));
            }
        })
}

pub(in crate::daemon) struct CallAlertFollower {
    settings: watch::Receiver<CallAlertSettings>,
    waker: Waker,
}

impl Supervised for CallAlertFollower {
    async fn run(mut self, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                changed = self.settings.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    self.waker.wake();
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::mpsc;

    use aria_kit::audio::Stopper;
    use aria_settings::SettingsCache;
    use aria_voice::system_transcription::{
        AudioGate, Hears, Microphone, MicrophoneState, QuestionKind, SessionFlow, Sound,
    };

    use super::super::events::{self, SessionEvents};
    use super::*;

    fn app(id: &str) -> App {
        App {
            id: id.to_owned(),
            name: id.to_owned(),
        }
    }

    pub(in super::super) fn in_call(id: &str) -> AppAudio {
        AppAudio {
            app: app(id),
            plays: true,
            records: true,
        }
    }

    const ASLEEP: Duration = Duration::from_secs(60);

    impl CallAlerts {
        /// Looks as `apps` begin what they do, and 5 s later.
        pub(in super::super) fn see(&self, now: &mut Instant, apps: &[AppAudio]) {
            for _ in 0..2 {
                self.look(*now, ASLEEP, || Ok(apps.to_vec())).unwrap();
                if self.read_site(*now, |_| None) {
                    self.look(*now, ASLEEP, || Ok(apps.to_vec())).unwrap();
                }
                *now += Duration::from_secs(5);
            }
        }
    }

    const ZOOM: &str = "us.zoom.xos";
    const BRAVE: &str = "com.brave.Browser";

    struct Fixture {
        alerts: CallAlerts,
        changes: Changes,
        told: mpsc::Receiver<Option<CallAlert>>,
        now: Instant,
        store: SettingsStore,
        home: tempfile::TempDir,
    }

    impl Fixture {
        fn new(settings: &str) -> Self {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("settings.toml");
            std::fs::write(&path, settings).unwrap();
            let cache = SettingsCache::open(path, home.path().to_path_buf()).unwrap();
            let changes = Changes::new();
            let (tell, told) = mpsc::channel();
            let events = SessionEventEmitter::forwarded_by(move |event| {
                if let SessionEvent::CallAlert(alert) = event {
                    let _ = tell.send(alert);
                }
            });
            Self {
                alerts: CallAlerts::new(cache.call_alerts(), changes.waker(), events),
                changes,
                told,
                now: Instant::now(),
                store: SettingsStore::new(Arc::new(cache)),
                home,
            }
        }

        fn alerting(apps: &[&str]) -> Self {
            let mut fixture = Self::new("");
            let mut on = Vec::new();
            for app in apps {
                on.push(in_call(app));
                fixture.see(&on);
                assert_eq!(fixture.app().as_deref(), Some(*app));
            }
            fixture
        }

        fn see(&mut self, apps: &[AppAudio]) {
            self.alerts.see(&mut self.now, apps);
        }

        fn app(&self) -> Option<String> {
            self.alerts.current().map(|alert| alert.app.id)
        }

        fn id(&self) -> u32 {
            self.alerts.current().unwrap().id
        }

        /// The capture ends once the returned `CaptureEnd` is set.
        fn begin(&self, flow: SessionFlow, length: RecordedLength) -> (CaptureEnd, FlowControl) {
            let flow = FlowControl::new(
                flow,
                AudioGate::new(None, true),
                Stopper::new(),
                events::tests::unheard(),
            );
            let capture_end = CaptureEnd::default();
            self.alerts.session_began(Session {
                capture_end: capture_end.clone(),
                length,
                flow: flow.clone(),
            });
            (capture_end, flow)
        }

        fn overrides(&self) -> String {
            std::fs::read_to_string(self.home.path().join("settings.toml")).unwrap()
        }
    }

    #[test]
    fn an_alert_is_told_once_as_it_comes_and_as_it_goes() {
        let mut fixture = Fixture::new("");
        fixture.see(&[in_call(ZOOM)]);
        fixture.see(&[in_call(ZOOM)]);
        let alert = fixture.alerts.current();
        assert_eq!(
            alert.as_ref().map(|alert| alert.app.id.as_str()),
            Some(ZOOM)
        );
        assert_eq!(fixture.told.try_recv(), Ok(alert));
        assert!(fixture.told.try_recv().is_err());

        fixture.see(&[]);
        assert_eq!(fixture.told.try_recv(), Ok(None));
        assert_eq!(fixture.alerts.current(), None);
    }

    const MEET: &str = "Google Meet";

    impl Fixture {
        /// The app has done both for 5 s, and its site is still to be read.
        fn lasting(settings: &str, apps: &[AppAudio]) -> Self {
            let mut fixture = Self::new(settings);
            // The thread that reads goes by the real time.
            fixture.now -= Duration::from_secs(5);
            fixture.look(apps);
            fixture.now += Duration::from_secs(5);
            fixture.look(apps);
            fixture
        }

        fn look(&self, apps: &[AppAudio]) {
            let looked = self.alerts.look(self.now, ASLEEP, || Ok(apps.to_vec()));
            looked.unwrap();
        }

        fn told_names(&self) -> Vec<Option<(u32, String)>> {
            let named = |alert: CallAlert| (alert.id, alert.call_name().to_owned());
            self.told.try_iter().map(|alert| alert.map(named)).collect()
        }
    }

    #[test]
    fn a_chosen_call_gets_a_note_once_it_is_followed() {
        let call = [in_call(BRAVE)];
        let fixture = Fixture::alerting(&[BRAVE]);
        let (id, now) = (fixture.id(), fixture.now);
        let chosen = fixture.alerts.call(id, now, ASLEEP, || Ok(call.to_vec()));
        let flow = SessionFlow::alerted(chosen.unwrap(), ASLEEP);
        let events = SessionEvents::new("s".into(), SessionEventEmitter::forwarded_by(|_| {}));
        let gate = AudioGate::new(flow.listen(), true);
        let control = FlowControl::new(flow, gate, Stopper::new(), events);
        let music = AppAudio {
            records: false,
            ..in_call("com.apple.Music")
        };
        let apps = [in_call(BRAVE), music];
        let look = |number| {
            let now = now + LOOK * number;
            let seen = fixture.alerts.seen(now);
            control.look(
                &CaptureEnd::default(),
                now,
                ASLEEP,
                Some(&apps),
                &Sound::default(),
                seen,
            );
        };
        look(0);
        let chosen = control.snapshot();
        assert_eq!(chosen.call.as_deref(), Some(BRAVE));
        assert_eq!(control.call_name(), None);

        (1..30).for_each(look);
        assert!(control.call().is_some());
        assert_eq!(control.snapshot(), chosen, "nobody sees a change");
        assert_eq!(control.call_name().as_deref(), Some(BRAVE));
    }

    #[test]
    fn a_read_that_hangs_holds_up_neither_the_alert_nor_a_look() {
        let call = [in_call(BRAVE)];
        let mut fixture = Fixture::lasting("", &call);
        let (started, starts) = mpsc::channel();
        let (answer, answered) = mpsc::channel();
        thread::scope(|scope| {
            let (alerts, now) = (&fixture.alerts, fixture.now);
            let reading = scope.spawn(move || {
                alerts.read_site(now, |_| {
                    started.send(()).unwrap();
                    answered.recv().unwrap()
                })
            });
            starts.recv().unwrap();
            let after = now + Duration::from_millis(500);
            let looked = alerts.look(after, ASLEEP, || Ok(call.to_vec()));
            looked.unwrap();
            answer.send(Some(MEET)).unwrap();
            assert!(reading.join().unwrap());
        });
        fixture.now += Duration::from_secs(1);
        fixture.look(&call);

        let id = fixture.id();
        let named = |name: &str| Some((id, name.to_owned()));
        assert_eq!(fixture.told_names(), [named(BRAVE), named(MEET)]);
    }

    #[test]
    fn the_thread_reads_only_for_an_alert_and_ends_with_the_alerts() {
        let off = "[transcription]\ncall_alerts = false\n";
        for (settings, is_readable, is_read) in
            [("", true, true), (off, true, false), ("", false, false)]
        {
            let call = [in_call(BRAVE)];
            let fixture = Fixture::lasting(settings, &call);
            if !is_readable {
                let failed = || Err(system_audio::Error::UnsupportedOs);
                assert!(fixture.alerts.look(fixture.now, ASLEEP, failed).is_err());
            }
            let (tell, read) = mpsc::channel();
            thread::scope(|scope| {
                scope.spawn(|| {
                    fixture.alerts.name_calls(|app| {
                        tell.send(app.id.clone()).unwrap();
                        Some(MEET)
                    });
                });
                let wait = Duration::from_millis(if is_read { 5_000 } else { 100 });
                let was_read = read.recv_timeout(wait).is_ok();
                fixture.alerts.stop();
                assert_eq!(was_read, is_read);
            });
            assert!(read.try_recv().is_err(), "once is enough");
        }
    }

    #[test]
    fn an_alert_that_was_turned_off_is_read_no_more() {
        let mut fixture = Fixture::alerting(&[BRAVE]);
        fixture
            .alerts
            .turn_off(fixture.id(), &fixture.store)
            .unwrap();
        fixture.now += Duration::from_secs(60);
        let read = |_: &App| panic!("nobody may look");
        assert!(!fixture.alerts.read_site(fixture.now, read));
    }

    #[test]
    fn a_session_has_the_name_of_the_alerts_call_at_once() {
        let call = [in_call(BRAVE)];
        let fixture = Fixture::lasting("", &call);
        fixture.alerts.read_site(fixture.now, |_| Some(MEET));
        fixture.look(&call);
        let (id, now) = (fixture.id(), fixture.now);
        let gate = AudioGate::new(None, true);
        let name = |flow: &SessionFlow| flow.snapshot(&"s".into(), &gate).call;

        let chosen = fixture.alerts.call(id, now, ASLEEP, || Ok(call.to_vec()));
        let chosen = SessionFlow::alerted(chosen.unwrap(), ASLEEP);
        assert_eq!(name(&chosen).as_deref(), Some(MEET));

        let mut session = Following::after(fixture, &call, 1);
        session.for_seconds(1, &call, &[]);
        assert_eq!(name(&session.flow).as_deref(), Some(MEET));
        assert_eq!(
            session.flow.call_without_site(),
            None,
            "nothing is left to read"
        );
    }

    #[test]
    fn the_first_site_found_counts_for_the_alert_and_the_session() {
        let fixture = Fixture::alerting(&[BRAVE]);
        let find = |site| fixture.alerts.find_site(&app(BRAVE), |_| Some(site));
        assert_eq!(find(MEET).as_deref(), Some(MEET));
        assert_eq!(find("Zoom").as_deref(), Some(MEET));
        fixture.look(&[in_call(BRAVE)]);
        let alert = fixture.alerts.current().unwrap();
        assert_eq!(alert.call_name(), MEET);
    }

    #[test]
    fn the_settings_choose_the_apps() {
        let mut fixture = Fixture::new(
            "[transcription]\ncall_alerts = false\n\
             [application_overrides.\"us.zoom.xos\"]\ncall_alerts = true\n",
        );
        fixture.see(&[in_call(ZOOM)]);
        fixture.see(&[in_call(BRAVE), in_call(ZOOM)]);
        assert_eq!(fixture.app().as_deref(), Some(ZOOM));
    }

    #[test]
    fn a_stopped_session_answers_every_call_on_during_it() {
        let both = [in_call(ZOOM), in_call(BRAVE)];
        let mut fixture = Fixture::alerting(&[ZOOM, BRAVE]);
        let (capture_end, _) = fixture.begin(
            SessionFlow::hearing_everything(),
            RecordedLength::of_audio(),
        );
        fixture.see(&both);
        assert_eq!(fixture.app(), None);

        capture_end.set();
        fixture.see(&both);
        assert_eq!(fixture.app(), None);

        let mut fixture = Fixture::alerting(&[ZOOM]);
        let (capture_end, _) = fixture.begin(
            SessionFlow::hearing_everything(),
            RecordedLength::of_audio(),
        );
        capture_end.set();
        fixture.see(&[in_call(ZOOM)]);
        assert_eq!(fixture.app(), None, "it was over before a look");
    }

    #[test]
    fn a_session_that_recorded_nothing_leaves_the_alert_as_it_was() {
        let mut fixture = Fixture::alerting(&[ZOOM]);
        let before = fixture.alerts.current();
        let (capture_end, _) =
            fixture.begin(SessionFlow::hearing_everything(), RecordedLength::default());
        fixture.see(&[in_call(ZOOM)]);
        assert_eq!(fixture.alerts.current(), None);

        capture_end.set();
        fixture.see(&[in_call(ZOOM)]);
        assert_eq!(fixture.alerts.current(), before);
    }

    #[test]
    fn an_unreadable_app_list_does_not_hold_finished_sessions() {
        let fixture = Fixture::new("");
        let (end, _) = fixture.begin(SessionFlow::hearing_everything(), RecordedLength::default());
        end.set();
        let failed = || Err(system_audio::Error::UnsupportedOs);
        assert!(fixture.alerts.look(fixture.now, ASLEEP, failed).is_err());
        assert!(lock(&fixture.alerts.sessions).is_empty());
    }

    #[test]
    fn a_stopped_watcher_releases_sessions_and_takes_no_more() {
        let fixture = Fixture::new("");
        fixture.begin(
            SessionFlow::hearing_everything(),
            RecordedLength::of_audio(),
        );
        fixture.alerts.stop();
        fixture.begin(SessionFlow::hearing_everything(), RecordedLength::default());
        assert!(lock(&fixture.alerts.sessions).is_empty());
    }

    #[test]
    fn a_session_whose_call_ended_leaves_another_call_to_alert_for() {
        let mut fixture = Fixture::alerting(&[BRAVE, ZOOM]);
        let call = fixture
            .alerts
            .call(fixture.id(), fixture.now, ASLEEP, || {
                Ok(vec![in_call(BRAVE), in_call(ZOOM)])
            })
            .unwrap();
        let (capture_end, flow) = fixture.begin(
            SessionFlow::alerted(call, ASLEEP),
            RecordedLength::of_audio(),
        );
        let began = Instant::now();
        for (after, apps) in [(0, vec![in_call(ZOOM)]), (4, vec![in_call(ZOOM)])]
            .into_iter()
            .chain([(5, vec![]), (10, vec![])])
        {
            flow.look(
                &capture_end,
                began + Duration::from_secs(after),
                ASLEEP,
                Some(&apps),
                &Sound::default(),
                SeenCalls::default(),
            );
        }
        assert_eq!(flow.end(), Some(StopReason::CallEnded));
        fixture.see(&[in_call(BRAVE)]);
        assert_eq!(fixture.app(), None, "it may still record");

        capture_end.set();
        fixture.see(&[in_call(BRAVE)]);
        assert_eq!(fixture.app().as_deref(), Some(BRAVE));
    }

    #[test]
    fn unreadable_apps_take_the_alert_back() {
        let mut fixture = Fixture::alerting(&[ZOOM]);
        let before = fixture.alerts.current();

        let looked = fixture.alerts.look(fixture.now, ASLEEP, || {
            Err(system_audio::Error::UnsupportedOs)
        });
        assert!(looked.is_err());
        assert_eq!(fixture.alerts.current(), None);

        fixture.see(&[in_call(ZOOM)]);
        assert_eq!(fixture.alerts.current(), before, "the same call");
    }

    #[test]
    fn a_call_is_refused_only_once_it_is_known_to_be_over() {
        let fixture = Fixture::alerting(&[ZOOM]);
        let id = fixture.id();
        let Fixture { alerts, now, .. } = &fixture;
        let after = |seconds| *now + Duration::from_secs(seconds);
        let muted = AppAudio {
            records: false,
            ..in_call(ZOOM)
        };
        let is_on =
            |id, now, apps: Vec<AppAudio>| alerts.call(id, now, ASLEEP, || Ok(apps)).is_some();

        assert!(is_on(id, after(0), vec![in_call(ZOOM)]));
        assert!(!is_on(id.wrapping_add(1), after(0), vec![in_call(ZOOM)]));
        assert!(is_on(id, after(1), vec![muted.clone()]));
        assert!(is_on(id, after(50), vec![muted]), "a long mute");
        let unreadable = alerts.call(id, after(51), ASLEEP, || {
            Err(system_audio::Error::UnsupportedOs)
        });
        assert!(unreadable.is_some(), "the person pressed Transcribe");
        assert!(is_on(id, after(52), vec![]));
        assert!(!is_on(id, after(56), vec![]));
    }

    const VIDEO: &str = "com.apple.Safari";
    const FILTER: &str = "ai.krisp.krispMac";
    const LOOK: Duration = Duration::from_millis(200);

    /// A session that the person started without naming a call.
    struct Following {
        fixture: Fixture,
        flow: SessionFlow,
        sound: Sound,
        apps: Vec<AppAudio>,
        began: Instant,
    }

    impl Following {
        fn after(mut fixture: Fixture, apps: &[AppAudio], seconds: u64) -> Self {
            let look = fixture
                .alerts
                .look(fixture.now, ASLEEP, || Ok(apps.to_vec()));
            look.unwrap();
            fixture.now += Duration::from_secs(seconds);
            Self {
                began: fixture.now,
                fixture,
                flow: SessionFlow::following_calls(ASLEEP),
                sound: Sound::default(),
                apps: apps.to_vec(),
            }
        }

        /// The alerts look only as an app changes what it does.
        fn for_seconds(&mut self, seconds: u64, apps: &[AppAudio], sounding: &[&str]) -> &mut Self {
            let Fixture { alerts, now, .. } = &mut self.fixture;
            if self.apps != apps {
                self.apps = apps.to_vec();
                alerts.look(*now, ASLEEP, || Ok(apps.to_vec())).unwrap();
            }
            for _ in 0..seconds * 5 {
                let seen = alerts.seen(*now);
                self.flow.look(*now, ASLEEP, Some(apps), &self.sound, seen);
                *now += LOOK;
                let Some(listen) = self.flow.listen() else {
                    return self;
                };
                let is_heard = match &listen.hears {
                    Hears::Everything => !sounding.is_empty(),
                    Hears::App(app) => sounding.contains(&app.as_str()),
                };
                if is_heard {
                    self.sound.recorded += LOOK;
                }
                let before = self.sound.probed.take();
                self.sound.probed = listen.probe.map(|app| {
                    let before = before.filter(|(probed, _)| *probed == app);
                    let more = if sounding.contains(&app.as_str()) {
                        LOOK
                    } else {
                        Duration::ZERO
                    };
                    let heard = before.map_or(more, |(_, heard)| heard + more);
                    (app, heard)
                });
            }
            self
        }

        fn call(&self) -> Option<&str> {
            self.flow.call().map(|app| app.id.as_str())
        }

        /// Since which second of the session the microphone is kept.
        fn kept_since(&self) -> Option<u64> {
            let Microphone::OpenSince(ago) = self.flow.microphone() else {
                return None;
            };
            let looked = self.fixture.now - LOOK;
            Some((looked - ago).duration_since(self.began).as_secs())
        }

        fn asks(&self) -> Option<QuestionKind> {
            let snapshot = self.flow.snapshot(&"s".into(), &AudioGate::new(None, true));
            snapshot.question.map(|question| question.kind)
        }

        fn is_waiting(&self) -> bool {
            self.flow.microphone() == Microphone::Held
        }
    }

    #[test]
    fn a_silent_call_joined_after_the_start_is_followed_once_it_lasted() {
        let call = [in_call(BRAVE)];
        let mut session = Following::after(Fixture::new(""), &[], 0);
        session.for_seconds(22, &[], &[]).for_seconds(4, &call, &[]);
        assert!(session.is_waiting());

        session.for_seconds(2, &call, &[]);

        assert_eq!(session.call(), Some(BRAVE));
        assert_eq!(session.kept_since(), Some(22), "what was said before isn't");
        let gate = AudioGate::new(None, true);
        let shown = session.flow.snapshot(&"s".into(), &gate).microphone;
        assert_eq!(shown, MicrophoneState::On);
    }

    #[test]
    fn only_a_proven_call_ends_the_session_and_another_app_asks() {
        let on = [in_call(BRAVE)];
        let after = |seconds, sounding: &[&str]| {
            let mut session = Following::after(Fixture::new(""), &[], 0);
            session
                .for_seconds(20, &[], &[])
                .for_seconds(7, &on, &[])
                .for_seconds(seconds, &on, sounding);
            assert_eq!(session.call(), Some(BRAVE));
            session
        };
        let mut passing = after(0, &[]);
        passing.for_seconds(6, &[], &[]);
        assert_eq!(passing.flow.end(), None);
        assert_eq!(passing.asks(), Some(QuestionKind::CallOver));
        assert_eq!(passing.flow.microphone(), Microphone::Closed);
        assert!(passing.flow.listen().is_some(), "it goes on hearing");
        let site = "Google Meet";
        passing.flow.set_call_site(passing.fixture.now, site);
        assert_eq!(passing.flow.end(), Some(StopReason::CallEnded), "late");

        let mut silent = after(0, &[]);
        silent.flow.set_call_site(silent.fixture.now, site);
        let mut heard = after(20, &[BRAVE]);
        for session in [&mut silent, &mut heard] {
            session.for_seconds(6, &[], &[]);
            assert_eq!(session.flow.end(), Some(StopReason::CallEnded));
        }
    }

    #[test]
    fn a_chosen_call_that_is_over_gives_way_only_to_one_that_is_heard() {
        let fixture = Fixture::alerting(&[ZOOM]);
        let call = fixture.alerts.call(fixture.id(), fixture.now, ASLEEP, || {
            Ok(vec![in_call(ZOOM)])
        });
        let mut session = Following::after(fixture, &[], 0);
        session.flow = SessionFlow::alerted(call.unwrap(), ASLEEP);
        session
            .for_seconds(6, &[], &[])
            .for_seconds(7, &[in_call(BRAVE)], &[]);
        assert_eq!(session.call(), None);

        session.for_seconds(65, &[in_call(BRAVE)], &[]);
        assert_eq!(session.call(), None);
        session.for_seconds(6, &[in_call(BRAVE)], &[BRAVE]);
        assert_eq!(session.call(), Some(BRAVE));
    }

    #[test]
    fn a_session_started_as_its_call_began_waits_only_for_the_rest_of_its_first_seconds() {
        let call = [in_call(BRAVE)];
        let mut session = Following::after(Fixture::new(""), &call, 2);
        session.for_seconds(2, &call, &[]);
        assert!(session.is_waiting());

        session.for_seconds(2, &call, &[]);

        assert_eq!(session.kept_since(), Some(0));
    }

    #[test]
    fn a_silent_call_that_already_lasted_opens_the_microphone_at_once() {
        let call = [in_call(BRAVE)];
        for is_answered in [false, true] {
            let mut session = Following::after(Fixture::new(""), &call, 60);
            lock(&session.fixture.alerts.decision).answer(|_| is_answered);
            session.for_seconds(1, &call, &[]);
            assert_eq!(session.call(), Some(BRAVE));
            assert_eq!(session.kept_since(), Some(0));
        }
    }

    #[test]
    fn a_filter_that_was_on_before_the_start_never_opens_the_microphone_for_a_video() {
        let video = AppAudio {
            records: false,
            ..in_call(VIDEO)
        };
        let apps = [in_call(FILTER), video];
        let mut session = Following::after(Fixture::new(""), &apps, 60);
        for _ in 0..40 {
            session.for_seconds(1, &apps, &[VIDEO]);
            assert_eq!(session.call(), None);
            assert_eq!(session.kept_since(), None);
        }
        assert_eq!(session.flow.microphone(), Microphone::Closed);
    }

    #[test]
    fn only_an_app_that_goes_on_sounding_keeps_a_silent_call_waiting() {
        let plays = AppAudio {
            records: false,
            ..in_call(VIDEO)
        };
        let apps = [in_call(BRAVE), plays.clone()];
        let mut session = Following::after(Fixture::new(""), &apps, 60);
        session.for_seconds(2, &apps, &[]);
        session.sound.recorded += LOOK;
        session.for_seconds(2, &apps, &[]);
        assert_eq!(session.call(), Some(BRAVE), "one ping");

        let apps = [in_call(FILTER), plays];
        let mut session = Following::after(Fixture::new(""), &apps, 60);
        session
            .for_seconds(5, &apps, &[VIDEO])
            .for_seconds(2, &apps, &[])
            .for_seconds(5, &apps, &[VIDEO]);
        assert_eq!(session.call(), None, "a short pause");
        session.for_seconds(4, &apps, &[]);
        assert_eq!(session.call(), Some(FILTER), "nothing tells it from a call");
    }

    #[test]
    fn an_app_beside_the_call_keeps_no_word_waiting_unless_it_sounds() {
        let plays = |app_id| AppAudio {
            records: false,
            ..in_call(app_id)
        };
        let apps = [in_call(BRAVE), plays(VIDEO)];
        let mut session = Following::after(Fixture::new(""), &[], 0);
        session
            .for_seconds(2, &apps, &[BRAVE])
            .for_seconds(5, &apps, &[]);
        assert_eq!(session.call(), Some(BRAVE), "it joined with a chime");

        for (before, seconds) in [(vec![plays(VIDEO)], 3), (vec![in_call(FILTER)], 1)] {
            let apps = [in_call(FILTER), plays(VIDEO)];
            let mut session = Following::after(Fixture::new(""), &before, 0);
            session.for_seconds(seconds, &before, &[VIDEO]);
            for _ in 0..40 {
                session.for_seconds(1, &apps, &[VIDEO]);
                assert_eq!(session.call(), None);
                assert_eq!(session.kept_since(), None);
            }
            assert_eq!(session.flow.microphone(), Microphone::Closed);
        }
    }

    #[test]
    fn several_calls_a_short_one_and_one_without_alerts_wait_for_sound() {
        let mut session = Following::after(Fixture::new(""), &[], 0);
        session
            .for_seconds(3, &[in_call(BRAVE)], &[])
            .for_seconds(6, &[], &[]);
        assert_eq!(session.flow.microphone(), Microphone::Closed);
        let both = [in_call(BRAVE), in_call("com.microsoft.teams2")];
        session.for_seconds(20, &both, &[]);
        assert!(session.is_waiting(), "nothing tells which one");

        let call = [in_call(BRAVE)];
        for settings in [
            "[transcription]\ncall_alerts = false\n",
            "[application_overrides.\"com.brave.Browser\"]\ncall_alerts = false\n",
        ] {
            let mut session = Following::after(Fixture::new(settings), &[], 0);
            session.for_seconds(20, &call, &[]);
            assert!(session.is_waiting(), "{settings}");
            session.for_seconds(6, &call, &[BRAVE]);
            assert_eq!(session.flow.microphone(), Microphone::Open);
        }
    }

    #[test]
    fn a_second_call_asks_and_a_filter_without_alerts_holds_nothing_up() {
        let teams = "com.microsoft.teams2";
        let both = [in_call(BRAVE), in_call(teams)];
        let mut session = Following::after(Fixture::new(""), &[], 0);
        session
            .for_seconds(7, &both[..1], &[])
            .for_seconds(3, &both, &[]);
        assert_eq!(session.call(), Some(BRAVE), "it was the only one");
        session.for_seconds(12, &both, &[teams]);
        let gate = AudioGate::new(None, true);
        let question = session.flow.snapshot(&"s".into(), &gate).question;
        assert_eq!(question.unwrap().kind, QuestionKind::AnotherCall);

        let settings = "[application_overrides.\"ai.krisp.krispMac\"]\ncall_alerts = false\n";
        let filter = in_call(FILTER);
        let mut session = Following::after(Fixture::new(settings), &[], 0);
        session
            .for_seconds(10, std::slice::from_ref(&filter), &[])
            .for_seconds(7, &[filter, in_call(BRAVE)], &[]);
        assert_eq!(session.kept_since(), Some(10));
    }

    #[test]
    fn an_app_can_be_turned_off_by_its_alert_even_a_gone_one() {
        let kept = "[application_overrides.\"com.apple.Notes\"]\nexcluded = true # mine\n";
        let mut fixture = Fixture::new(kept);
        fixture.see(&[in_call(ZOOM)]);
        let id = fixture.id();
        fixture.see(&[]);
        assert_eq!(fixture.alerts.current(), None);

        let turn_off = |id| fixture.alerts.turn_off(id, &fixture.store).unwrap();
        assert_eq!(turn_off(id.wrapping_add(1)), None);
        assert_eq!(turn_off(id), Some(true));

        assert!(!fixture.alerts.includes(ZOOM));
        assert!(fixture.alerts.includes(BRAVE));
        let written = fixture.overrides();
        assert!(written.contains(kept), "{written}");
        assert!(written.contains("[application_overrides.\"us.zoom.xos\"]\ncall_alerts = false"));
    }

    #[test]
    fn turning_an_app_off_takes_its_alert_back_before_the_next_look() {
        for app in [ZOOM, "My Game"] {
            let fixture = Fixture::alerting(&[BRAVE, app]);
            let id = fixture.id();
            fixture.alerts.turn_off(id, &fixture.store).unwrap();
            assert_eq!(fixture.alerts.current(), None, "{app}");
        }
    }

    #[test]
    fn a_choice_in_the_settings_wins_over_one_kept_in_memory() {
        let on = "[application_overrides.\"us.zoom.xos\"]\ncall_alerts = true\n";
        for (settings, is_included) in [(on, true), ("", false)] {
            let fixture = Fixture::new(settings);
            lock(&fixture.alerts.turned_off).insert(ZOOM.to_owned());
            assert_eq!(fixture.alerts.includes(ZOOM), is_included);
        }
    }

    #[test]
    fn an_app_whose_id_cant_be_stored_is_quiet_until_the_daemon_exits() {
        let mut fixture = Fixture::alerting(&["My Game"]);
        let turned_off = fixture.alerts.turn_off(fixture.id(), &fixture.store);
        assert_eq!(turned_off.unwrap(), Some(false));

        fixture.see(&[in_call("My Game")]);
        fixture.see(&[]);
        fixture.see(&[in_call("My Game")]);
        assert_eq!(fixture.app(), None);
        assert_eq!(fixture.overrides(), "");
    }

    #[test]
    fn an_app_can_be_turned_off_while_alerts_are_off_everywhere() {
        let fixture = Fixture::alerting(&[ZOOM]);
        let id = fixture.id();
        fixture.alerts.forget();
        assert_eq!(fixture.alerts.current(), None);
        let turned_off = fixture.alerts.turn_off(id, &fixture.store);
        assert_eq!(turned_off.unwrap(), Some(true));
    }

    #[tokio::test]
    async fn a_settings_change_ends_the_wait() {
        let Fixture {
            alerts,
            mut changes,
            store,
            home: _home,
            ..
        } = Fixture::new("");
        let shutdown = CancellationToken::new();
        let following = tokio::spawn(alerts.settings_follower().run(shutdown.clone()));
        let waiting = tokio::task::spawn_blocking(move || changes.wait(None));

        assert!(store.turn_off_call_alerts(ZOOM).unwrap());

        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the change ends the wait")
            .unwrap();
        shutdown.cancel();
        following.await.unwrap();
    }
}
