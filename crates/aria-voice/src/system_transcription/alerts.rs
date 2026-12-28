//! Decides when to offer to transcribe another app's call.
//!
//! It knows which apps play and use a microphone, and hears none of them. So a
//! call here is any app that does both for a while.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_platform::app_audio::{App, AppAudio};

use super::tap::SLEPT;

/// How long an app plays and records before it alerts.
const LASTING: Duration = Duration::from_secs(5);
/// How long an app may stop playing and recording within one call. On a
/// hang-up, Meet in Brave let go of the sound 1.1 s after the microphone.
/// Another call dropped both for 2 s on mute.
pub(super) const SETTLE: Duration = Duration::from_secs(4);
/// How long an app may let go of the microphone within one call, as during a
/// long mute.
const MUTE: Duration = Duration::from_secs(60);
/// How long an alert waits to be told its call's website.
const NAMING: Duration = Duration::from_millis(500);
/// The first wait before a call is looked at again, or by its session.
pub const FIND_SITE_AGAIN: Duration = Duration::from_secs(3);
/// Each wait is twice as long as the one before, up to this many times the first.
const LONGEST_WAIT: u32 = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallAlert {
    /// The same for as long as the call lasts.
    pub id: u32,
    pub app: App,
    /// The name of the website the call is on, never its address.
    pub site: Option<Arc<str>>,
}

impl CallAlert {
    pub fn call_name(&self) -> &str {
        self.site.as_deref().unwrap_or(&self.app.name)
    }
}

#[derive(Clone, Debug)]
pub struct AlertedCall {
    pub(super) app: App,
    pub(super) site: Option<Arc<str>>,
    pub(super) lets_go: LetsGo,
}

#[derive(Debug, Default)]
pub struct SeenCalls {
    /// The one that is on in an app that may alert, also one that alerts no more.
    /// `None` when several are, because nothing tells which one the person means.
    pub(super) only: Option<AlertedCall>,
    /// By the app's ID.
    pub(super) sites: Vec<(String, Arc<str>)>,
}

impl SeenCalls {
    pub(super) fn site_of(&self, app: &App) -> Option<Arc<str>> {
        let mut sites = self.sites.iter();
        let (_, site) = sites.find(|(id, _)| *id == app.id)?;
        Some(Arc::clone(site))
    }
}

/// How long to wait before each look for a website. The person can bring the
/// call's tab to the front late, and most apps never have one.
#[derive(Clone, Copy, Debug)]
pub struct SiteWaits {
    next: Duration,
    longest: Duration,
}

impl SiteWaits {
    pub fn starting_with(first: Duration) -> Self {
        Self {
            next: first,
            longest: first * LONGEST_WAIT,
        }
    }

    pub fn next_wait(&mut self) -> Duration {
        let wait = self.next;
        self.next = (wait * 2).min(self.longest);
        wait
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LetsGo {
    of_both: Option<Instant>,
    of_microphone: Option<Instant>,
}

pub struct CallAlerts {
    /// In the order they began.
    calls: Vec<Call>,
    next_id: u32,
    alert: Option<CallAlert>,
    due: Option<Instant>,
    asleep: Option<Duration>,
    /// The call whose website the alert lacks.
    unnamed: Option<u32>,
}

struct Call {
    alert: CallAlert,
    does_both: bool,
    /// When `does_both` last changed.
    since: Instant,
    lets_go: LetsGo,
    has_lasted: bool,
    is_answered: bool,
    naming: Naming,
}

#[derive(Clone, Copy)]
enum Naming {
    /// Nobody may look yet, or the website is known.
    Idle,
    /// The alert waits since then for the first answer.
    First { since: Instant, is_asked: bool },
    /// There was no website. `None` while someone looks again.
    Again {
        at: Option<Instant>,
        waits: SiteWaits,
    },
}

impl CallAlerts {
    /// `first_id` keeps the IDs apart from those of an earlier run.
    pub fn new(first_id: u32) -> Self {
        Self {
            calls: Vec::new(),
            next_id: first_id,
            alert: None,
            due: None,
            asleep: None,
            unnamed: None,
        }
    }

    /// `asleep` is how long the machine has slept so far. `includes` takes an
    /// app's ID and says whether to alert for that app.
    pub fn look(
        &mut self,
        now: Instant,
        asleep: Duration,
        apps: &[AppAudio],
        is_recording: bool,
        includes: impl Fn(&str) -> bool,
    ) {
        let before = self.asleep.replace(asleep).unwrap_or(asleep);
        if asleep.saturating_sub(before) >= SLEPT {
            self.calls.clear();
        }
        self.calls.retain(|call| !call.lets_go.is_over(now));
        for call in &mut self.calls {
            call.see(now, apps);
        }
        for audio in apps.iter().filter(|audio| audio.plays && audio.records) {
            let is_seen = |call: &Call| call.alert.app.id == audio.app.id;
            if !self.calls.iter().any(is_seen) {
                self.calls.push(Call::new(now, self.next_id, &audio.app));
                self.next_id = self.next_id.wrapping_add(1);
            }
        }
        let may_alert =
            |call: &&Call| !is_recording && !call.is_answered && includes(&call.alert.app.id);
        let alerts = |call: &&Call| may_alert(call) && call.has_lasted && call.is_on(now);
        let newest = self.calls.iter().rfind(alerts).map(|call| call.alert.id);
        let mut waits_until = None;
        self.unnamed = None;
        if let Some(call) = self
            .calls
            .iter_mut()
            .find(|call| Some(call.alert.id) == newest)
            && call.alert.site.is_none()
        {
            self.unnamed = newest;
            waits_until = call.wait_for_name(now);
        }
        self.alert = self
            .calls
            .iter()
            .filter(alerts)
            .rfind(|call| call.is_named(now))
            .map(|call| call.alert.clone());
        self.due = self
            .calls
            .iter()
            .filter(may_alert)
            .filter_map(|call| call.due(now))
            .chain(waits_until)
            .min();
    }

    /// The calls seen so far never alert again in the apps for which `are` is
    /// true. `are` takes an app's ID.
    pub fn answer(&mut self, are: impl Fn(&str) -> bool) {
        for call in &mut self.calls {
            call.is_answered |= are(&call.alert.app.id);
        }
    }

    pub fn alert(&self) -> Option<&CallAlert> {
        self.alert.as_ref()
    }

    /// When to look again even if no app changes what it does.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    pub fn call(&self, id: u32, now: Instant) -> Option<AlertedCall> {
        let call = self.call_with(id)?;
        (!call.lets_go.is_over(now)).then(|| call.alerted())
    }

    pub fn site_due(&self) -> Option<Instant> {
        let call = self.call_with(self.unnamed?)?;
        match call.naming {
            Naming::First {
                since,
                is_asked: false,
            } => Some(since),
            Naming::Again { at, .. } => at,
            Naming::Idle | Naming::First { is_asked: true, .. } => None,
        }
    }

    /// The app to look for a website in, if that is due. Answer with
    /// [`Self::found_site`].
    pub fn look_for_site(
        &mut self,
        now: Instant,
        includes: impl Fn(&str) -> bool,
    ) -> Option<(u32, App)> {
        self.site_due().filter(|due| *due <= now)?;
        let id = self.unnamed?;
        let call = self.calls.iter_mut().find(|call| call.alert.id == id)?;
        if !call.is_on(now) || !includes(&call.alert.app.id) {
            return None;
        }
        match &mut call.naming {
            Naming::Idle => return None,
            Naming::First { is_asked, .. } => *is_asked = true,
            Naming::Again { at, .. } => *at = None,
        }
        Some((id, call.alert.app.clone()))
    }

    pub fn found_site(&mut self, id: u32, now: Instant, site: Option<&str>) {
        let Some(call) = self.calls.iter_mut().find(|call| call.alert.id == id) else {
            return;
        };
        if let Some(site) = site {
            call.name(site);
        } else if call.alert.site.is_none() {
            let mut waits = match call.naming {
                Naming::Again { waits, .. } => waits,
                Naming::Idle | Naming::First { .. } => SiteWaits::starting_with(FIND_SITE_AGAIN),
            };
            let at = Some(now + waits.next_wait());
            call.naming = Naming::Again { at, waits };
        }
    }

    /// Notes the website that the call in `app` is on. Returns the one that
    /// counts, which is the first one found.
    pub fn name_call_in(&mut self, app: &App, site: &str) -> Arc<str> {
        match self
            .calls
            .iter_mut()
            .find(|call| call.alert.app.id == app.id)
        {
            Some(call) => call.name(site),
            None => Arc::from(site),
        }
    }

    /// `includes` takes an app's ID and says whether it may alert.
    pub fn seen(&self, now: Instant, includes: impl Fn(&str) -> bool) -> SeenCalls {
        let mut on = self
            .calls
            .iter()
            .filter(|call| call.has_lasted(now) && call.is_on(now) && includes(&call.alert.app.id));
        let only = on.next().filter(|_| on.next().is_none());
        let named = self.calls.iter().filter(|call| !call.lets_go.is_over(now));
        SeenCalls {
            only: only.map(Call::alerted),
            sites: named
                .filter_map(|call| Some((call.alert.app.id.clone(), call.alert.site.clone()?)))
                .collect(),
        }
    }

    fn call_with(&self, id: u32) -> Option<&Call> {
        self.calls.iter().find(|call| call.alert.id == id)
    }

    /// A call that is still on at the next look counts as a new one.
    pub fn forget(&mut self) {
        self.calls.clear();
        self.alert = None;
        self.due = None;
        self.unnamed = None;
    }
}

impl Call {
    fn new(now: Instant, id: u32, app: &App) -> Self {
        Self {
            alert: CallAlert {
                id,
                app: app.clone(),
                site: None,
            },
            does_both: true,
            since: now,
            lets_go: LetsGo::default(),
            has_lasted: false,
            is_answered: false,
            naming: Naming::Idle,
        }
    }

    fn alerted(&self) -> AlertedCall {
        AlertedCall {
            app: self.alert.app.clone(),
            site: self.alert.site.clone(),
            lets_go: self.lets_go,
        }
    }

    /// Until when the alert waits for the website. `None` once it waits no more.
    fn wait_for_name(&mut self, now: Instant) -> Option<Instant> {
        if let Naming::Idle = self.naming {
            self.naming = Naming::First {
                since: now,
                is_asked: false,
            };
        }
        match self.naming {
            Naming::First { since, .. } => Some(since + NAMING).filter(|until| *until > now),
            Naming::Idle | Naming::Again { .. } => None,
        }
    }

    fn is_named(&self, now: Instant) -> bool {
        match self.naming {
            Naming::First { since, .. } => now.duration_since(since) >= NAMING,
            Naming::Idle => self.alert.site.is_some(),
            Naming::Again { .. } => true,
        }
    }

    fn name(&mut self, site: &str) -> Arc<str> {
        self.naming = Naming::Idle;
        Arc::clone(self.alert.site.get_or_insert_with(|| Arc::from(site)))
    }

    fn see(&mut self, now: Instant, apps: &[AppAudio]) {
        self.lets_go.see(now, &self.alert.app, apps);
        let does_both = apps
            .iter()
            .any(|audio| audio.app.id == self.alert.app.id && audio.plays && audio.records);
        if does_both != self.does_both {
            self.does_both = does_both;
            self.since = now;
        }
        self.has_lasted = self.has_lasted(now);
    }

    /// Also between two looks, because nobody looks for it while a session
    /// records.
    fn has_lasted(&self, now: Instant) -> bool {
        self.has_lasted || self.does_both && now.duration_since(self.since) >= LASTING
    }

    fn is_on(&self, now: Instant) -> bool {
        self.does_both || now.duration_since(self.since) < SETTLE
    }

    fn due(&self, now: Instant) -> Option<Instant> {
        match (self.does_both, self.has_lasted) {
            (true, false) => Some(self.since + LASTING),
            (false, true) if self.is_on(now) => Some(self.since + SETTLE),
            (true, true) | (false, _) => None,
        }
    }
}

impl LetsGo {
    pub(super) fn see(&mut self, now: Instant, app: &App, apps: &[AppAudio]) {
        let audio = apps.iter().find(|audio| audio.app.id == app.id);
        let (plays, records) = audio.map_or((false, false), |it| (it.plays, it.records));
        self.of_both = (!plays && !records).then(|| self.of_both.unwrap_or(now));
        self.of_microphone = (!records).then(|| self.of_microphone.unwrap_or(now));
    }

    pub(super) fn is_over(self, now: Instant) -> bool {
        let has_passed = |since: Option<Instant>, most| {
            since.is_some_and(|since| now.duration_since(since) >= most)
        };
        has_passed(self.of_both, SETTLE) || has_passed(self.of_microphone, MUTE)
    }

    pub(super) fn is_of_microphone(self) -> bool {
        self.of_microphone.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::super::calls::tests::audio;
    use super::*;

    const ZOOM: &str = "us.zoom.xos";
    const BRAVE: &str = "com.brave.Browser";
    const FIRST: u32 = 7;

    struct Shown {
        alerts: CallAlerts,
        now: Instant,
        asleep: Duration,
        is_recording: bool,
        excluded: &'static str,
        site: Option<&'static str>,
        is_hanging: bool,
        read: Vec<String>,
    }

    impl Shown {
        fn new() -> Self {
            Self {
                alerts: CallAlerts::new(FIRST),
                now: Instant::now(),
                asleep: Duration::from_secs(60),
                is_recording: false,
                excluded: "",
                site: None,
                is_hanging: false,
                read: Vec::new(),
            }
        }

        fn alerting() -> Self {
            let mut shown = Self::new();
            shown.hold(5.0, &[call(ZOOM)]);
            assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
            shown
        }

        /// Looks once as it begins, then whenever a look is due.
        fn hold(&mut self, seconds: f64, apps: &[AppAudio]) {
            let until = self.now + Duration::from_secs_f64(seconds);
            self.look(apps);
            while let Some(due) = self.alerts.due().filter(|due| *due <= until) {
                assert!(due > self.now, "it would look forever");
                self.now = due;
                self.look(apps);
            }
            self.now = until;
        }

        fn look(&mut self, apps: &[AppAudio]) {
            self.look_once(apps);
            if !self.is_hanging && self.read_site() {
                self.look_once(apps);
            }
        }

        fn read_site(&mut self) -> bool {
            let excluded = self.excluded;
            let due = self.alerts.look_for_site(self.now, |id| id != excluded);
            let Some((id, app)) = due else {
                return false;
            };
            self.read.push(app.id);
            self.alerts.found_site(id, self.now, self.site);
            true
        }

        fn look_once(&mut self, apps: &[AppAudio]) {
            let excluded = self.excluded;
            self.alerts
                .look(self.now, self.asleep, apps, self.is_recording, |id| {
                    id != excluded
                });
        }

        fn name(&self) -> Option<(&str, u32)> {
            let alert = self.alerts.alert()?;
            Some((alert.call_name(), alert.id))
        }

        fn alert(&self) -> Option<(&str, u32)> {
            let alert = self.alerts.alert()?;
            Some((alert.app.id.as_str(), alert.id))
        }

        fn app_of(&self, id: u32) -> Option<String> {
            self.alerts.call(id, self.now).map(|call| call.app.id)
        }
    }

    fn call(id: &str) -> AppAudio {
        audio(id, true, true)
    }

    fn muted(id: &str) -> AppAudio {
        audio(id, true, false)
    }

    #[test]
    fn an_app_that_does_both_for_5_seconds_alerts_once() {
        let mut shown = Shown::new();
        shown.hold(4.9, &[call(ZOOM)]);
        assert_eq!(shown.alert(), None);

        shown.hold(0.1, &[call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
        assert_eq!(shown.alerts.due(), None, "nothing is left to decide");
        shown.hold(3_600.0, &[call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
    }

    const MEET: &str = "Google Meet";

    #[test]
    fn an_alert_has_its_calls_site_from_the_start() {
        let mut shown = Shown::new();
        shown.site = Some(MEET);
        shown.hold(4.9, &[call(BRAVE)]);
        assert!(shown.read.is_empty(), "it can still be anything");
        shown.hold(0.1, &[call(BRAVE)]);

        assert_eq!(shown.name(), Some((MEET, FIRST)));
        shown.hold(3_600.0, &[call(BRAVE)]);
        assert_eq!(shown.alerts.site_due(), None);
        assert_eq!(shown.read, [BRAVE], "a site stays");
    }

    #[test]
    fn a_slow_answer_corrects_the_alert_under_its_id() {
        let mut shown = Shown::new();
        shown.is_hanging = true;
        shown.hold(5.4, &[call(BRAVE)]);
        assert_eq!(shown.name(), None);
        shown.hold(0.1, &[call(BRAVE)]);
        assert_eq!(shown.name(), Some((BRAVE, FIRST)));

        shown.site = Some(MEET);
        assert!(shown.read_site());
        shown.look(&[call(BRAVE)]);
        assert_eq!(shown.name(), Some((MEET, FIRST)));
    }

    #[test]
    fn a_call_without_a_site_is_read_again_ever_later() {
        let mut shown = Shown::alerting();
        let mut waits = Vec::new();
        while waits.len() < 6 {
            let due = shown.alerts.site_due().unwrap();
            waits.push((due - shown.now).as_secs());
            shown.now = due;
            assert!(shown.read_site());
            assert_eq!(shown.name(), Some((ZOOM, FIRST)), "it stays meanwhile");
        }
        assert_eq!(waits, [3, 6, 12, 24, 30, 30]);

        shown.site = Some(MEET);
        shown.now = shown.alerts.site_due().unwrap();
        shown.look(&[call(ZOOM)]);
        assert_eq!(
            shown.name(),
            Some((MEET, FIRST)),
            "the tab came to the front"
        );
        assert_eq!(shown.alerts.site_due(), None);
    }

    #[test]
    fn no_site_is_read_without_an_alert_that_lacks_one() {
        for app in [muted(ZOOM), audio(ZOOM, false, true)] {
            let mut shown = Shown::new();
            shown.hold(600.0, &[app]);
            assert!(shown.read.is_empty());
        }
        let mut off = Shown::new();
        off.excluded = ZOOM;
        off.hold(600.0, &[call(ZOOM)]);
        assert!(off.read.is_empty());

        let end: [fn(&mut Shown); 4] = [
            |shown| shown.excluded = ZOOM,
            |shown| shown.alerts.answer(|_| true),
            |shown| shown.is_recording = true,
            |shown| shown.alerts.forget(),
        ];
        for end in end {
            let mut shown = Shown::alerting();
            end(&mut shown);
            shown.look(&[call(ZOOM)]);
            assert_eq!(shown.alerts.site_due(), None);
            shown.now += Duration::from_secs(4);
            assert!(!shown.read_site());
        }
        let mut turned_off = Shown::alerting();
        turned_off.excluded = ZOOM;
        turned_off.now += Duration::from_secs(4);
        assert!(!turned_off.read_site(), "also before the next look");
    }

    #[test]
    fn an_app_that_does_only_one_never_alerts() {
        for app in [muted(ZOOM), audio(ZOOM, false, true)] {
            let mut shown = Shown::new();
            shown.hold(600.0, &[app]);
            assert_eq!((shown.alert(), shown.alerts.due()), (None, None));
        }
    }

    #[test]
    fn a_short_stop_keeps_the_alert_and_a_longer_one_takes_it_back() {
        for stopped in [vec![], vec![muted(ZOOM)], vec![audio(ZOOM, false, true)]] {
            let mut shown = Shown::alerting();
            shown.hold(3.9, &stopped);
            assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
            shown.hold(1.0, &[call(ZOOM)]);
            assert_eq!(shown.alert(), Some((ZOOM, FIRST)));

            shown.hold(4.0, &stopped);
            assert_eq!(shown.alert(), None);
            assert_eq!(shown.alerts.due(), None);
        }
    }

    #[test]
    fn the_same_call_comes_back_with_its_id() {
        let mut shown = Shown::alerting();
        shown.hold(59.0, &[muted(ZOOM)]);
        assert_eq!(shown.alert(), None);
        shown.hold(1.0, &[call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)), "a long mute");

        shown.hold(600.0, &[audio(ZOOM, false, true)]);
        assert_eq!(shown.alert(), None);
        shown.hold(3.0, &[]);
        shown.hold(1.0, &[call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)), "a long silence");
    }

    #[test]
    fn letting_go_for_long_makes_the_next_one_a_new_call() {
        for (seconds, stopped) in [(4.0, vec![]), (60.0, vec![muted(ZOOM)])] {
            let mut shown = Shown::alerting();
            shown.hold(seconds, &stopped);
            shown.hold(4.9, &[call(ZOOM)]);
            assert_eq!(shown.alert(), None);
            shown.hold(0.1, &[call(ZOOM)]);
            assert_eq!(shown.alert(), Some((ZOOM, FIRST + 1)));
        }
    }

    #[test]
    fn of_two_calls_the_one_that_began_last_alerts() {
        let mut shown = Shown::alerting();
        shown.hold(4.9, &[call(BRAVE), call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
        shown.hold(0.1, &[call(BRAVE), call(ZOOM)]);
        assert_eq!(shown.alert(), Some((BRAVE, FIRST + 1)));

        shown.hold(2.0, &[call(BRAVE)]);
        shown.hold(2.0, &[call(BRAVE), call(ZOOM)]);
        assert_eq!(shown.alert(), Some((BRAVE, FIRST + 1)));
        shown.hold(4.0, &[call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
    }

    #[test]
    fn a_session_answers_the_calls_seen_so_far() {
        let mut shown = Shown::alerting();
        shown.is_recording = true;
        shown.hold(10.0, &[call(ZOOM)]);
        assert_eq!((shown.alert(), shown.alerts.due()), (None, None));
        shown.hold(1.0, &[call(ZOOM), call(BRAVE)]);

        shown.is_recording = false;
        shown.alerts.answer(|_| true);
        shown.hold(600.0, &[call(ZOOM), call(BRAVE)]);
        assert_eq!(shown.alert(), None);
        shown.hold(30.0, &[call(ZOOM), muted(BRAVE)]);
        shown.hold(30.0, &[call(ZOOM), call(BRAVE)]);
        assert_eq!(shown.alert(), None, "a mute doesn't end the call");

        shown.hold(60.0, &[call(ZOOM)]);
        shown.hold(5.0, &[call(ZOOM), call(BRAVE)]);
        assert_eq!(shown.alert(), Some((BRAVE, FIRST + 2)), "a new call");
    }

    #[test]
    fn a_session_can_answer_one_app_or_none() {
        let mut shown = Shown::alerting();
        shown.is_recording = true;
        shown.hold(10.0, &[call(ZOOM), call(BRAVE)]);
        shown.is_recording = false;
        shown.hold(0.0, &[call(ZOOM), call(BRAVE)]);
        assert_eq!(shown.alert(), Some((BRAVE, FIRST + 1)), "as it was");

        shown.alerts.answer(|app| app == BRAVE);
        shown.hold(1.0, &[call(ZOOM), call(BRAVE)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
    }

    #[test]
    fn a_call_that_spans_a_sleep_is_over() {
        let mut shown = Shown::alerting();
        shown.asleep += Duration::from_secs(600);
        assert_eq!(shown.app_of(FIRST).as_deref(), Some(ZOOM));
        shown.hold(4.9, &[call(ZOOM)]);
        assert_eq!((shown.alert(), shown.app_of(FIRST)), (None, None));
        shown.hold(0.1, &[call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST + 1)));
    }

    #[test]
    fn an_app_with_alerts_off_gets_none_until_they_are_on_again() {
        let mut shown = Shown::alerting();
        shown.excluded = ZOOM;
        shown.hold(10.0, &[call(ZOOM)]);
        assert_eq!((shown.alert(), shown.alerts.due()), (None, None));
        shown.hold(5.0, &[call(ZOOM), call(BRAVE)]);
        assert_eq!(shown.alert(), Some((BRAVE, FIRST + 1)));

        shown.excluded = BRAVE;
        shown.hold(1.0, &[call(ZOOM), call(BRAVE)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST)));
    }

    #[test]
    fn an_id_names_its_call_until_that_is_over() {
        let zoom = Some(ZOOM.to_owned());
        let mut shown = Shown::alerting();
        assert_eq!(shown.app_of(FIRST), zoom);
        assert_eq!(shown.app_of(FIRST + 1), None);

        shown.hold(59.9, &[muted(ZOOM)]);
        assert_eq!((shown.alert(), shown.app_of(FIRST)), (None, zoom.clone()));
        shown.hold(0.1, &[muted(ZOOM)]);
        assert_eq!(shown.app_of(FIRST), None);

        let mut shown = Shown::alerting();
        shown.hold(3.9, &[]);
        assert_eq!(shown.app_of(FIRST), zoom);
        shown.hold(0.1, &[]);
        assert_eq!(shown.app_of(FIRST), None);
        shown.hold(10.0, &[call(ZOOM)]);
        assert_eq!(shown.app_of(FIRST), None, "a new call");
    }

    #[test]
    fn a_forgotten_call_begins_anew() {
        let mut shown = Shown::alerting();
        shown.alerts.forget();
        assert_eq!(shown.alert(), None);
        assert_eq!(shown.app_of(FIRST), None);

        shown.hold(5.0, &[call(ZOOM)]);
        assert_eq!(shown.alert(), Some((ZOOM, FIRST + 1)));
    }
}
