use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aria_kit::audio::Stopper;
use aria_platform::app_audio::{self, App, AppAudio};
use aria_platform::power;
use aria_primitives::error_chain;
use aria_voice::system_transcription::{
    Answer, Answered, AudioGate, CaptureEnd, FIND_SITE_AGAIN, FlowError, FlowSnapshot,
    MicrophoneState, SeenCalls, SessionFlow, SiteWaits, Sound, StopReason,
    SystemTranscriptionStage,
};

use super::events::SessionEvents;

const LOOK_EVERY: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub(super) struct FlowControl(Arc<Shared>);

struct Shared {
    began: Instant,
    flow: Mutex<Announced>,
    gate: AudioGate,
    stopper: Stopper,
    events: SessionEvents,
}

struct Announced {
    flow: SessionFlow,
    last: FlowSnapshot,
    /// The name of the call it followed last, also once that is over.
    call: Option<Arc<str>>,
}

impl Announced {
    fn note_call(&mut self) {
        // A chosen call has its name before the session follows it, so following it
        // may change nothing that others see.
        if self.flow.call().is_some() {
            self.call.clone_from(&self.last.call);
        }
    }
}

impl FlowControl {
    pub(super) fn new(
        flow: SessionFlow,
        gate: AudioGate,
        stopper: Stopper,
        events: SessionEvents,
    ) -> Self {
        let last = flow.snapshot(events.session_id(), &gate);
        events.emit(SystemTranscriptionStage::FlowChanged(last.clone()));
        let mut announced = Announced {
            flow,
            last,
            call: None,
        };
        announced.note_call();
        Self(Arc::new(Shared {
            began: Instant::now(),
            flow: Mutex::new(announced),
            gate,
            stopper,
            events,
        }))
    }

    pub(super) fn session(&self) -> &Arc<str> {
        self.0.events.session_id()
    }

    pub(super) fn snapshot(&self) -> FlowSnapshot {
        self.lock().flow.snapshot(self.session(), &self.0.gate)
    }

    /// `None` when something else ended the session.
    pub(super) fn end(&self) -> Option<StopReason> {
        self.lock().flow.end()
    }

    /// The name of the call it followed last, also once that is over.
    pub(super) fn call_name(&self) -> Option<Arc<str>> {
        self.lock().call.clone()
    }

    /// The app whose call it follows, heard alone or not.
    pub(super) fn call(&self) -> Option<App> {
        self.lock().flow.call().cloned()
    }

    pub(super) fn pause(&self) -> Result<(), FlowError> {
        self.change(|flow| flow.pause(Instant::now()))
    }

    pub(super) fn go_on(&self) -> Result<(), FlowError> {
        self.change(|flow| flow.go_on(Instant::now()))
    }

    pub(super) fn set_microphone(&self, is_wanted: bool) -> Result<(), FlowError> {
        self.change(|flow| flow.set_microphone(is_wanted))
    }

    pub(super) fn answer(&self, question: u32, answer: Answer) -> Result<Answered, FlowError> {
        self.change(|flow| flow.answer(Instant::now(), question, answer))
    }

    /// One lock covers the change, the capture, and the followers, so changes
    /// reach both in order.
    fn change<T>(&self, change: impl FnOnce(&mut SessionFlow) -> T) -> T {
        let mut announced = self.lock();
        let changed = change(&mut announced.flow);
        self.announce(&mut announced);
        changed
    }

    fn observe(&self, end: &CaptureEnd, update: impl FnOnce(&mut SessionFlow)) {
        let mut announced = self.lock();
        if self.is_stopping(end) {
            return;
        }
        update(&mut announced.flow);
        self.announce(&mut announced);
    }

    fn is_stopping(&self, end: &CaptureEnd) -> bool {
        end.has_come() || self.0.stopper.is_stopped()
    }

    fn announce(&self, announced: &mut Announced) {
        let flow = &announced.flow;
        self.0
            .gate
            .set(flow.listen(), flow.microphone(), flow.follows_calls());
        if announced.flow.end().is_some() {
            self.0.stopper.stop();
        }
        let now = announced.flow.snapshot(self.session(), &self.0.gate);
        if now != announced.last {
            if now.microphone != announced.last.microphone {
                tracing::info!(
                    microphone = shown(now.microphone),
                    after_seconds = self.0.began.elapsed().as_secs(),
                    "the session's microphone changed"
                );
            }
            announced.last = now.clone();
            self.0
                .events
                .emit(SystemTranscriptionStage::FlowChanged(now));
        }
        announced.note_call();
    }

    /// Follows the apps until the capture ends, then calls `stopped`.
    pub(super) fn watch(
        self,
        capture_end: CaptureEnd,
        seen: impl Fn(Instant) -> SeenCalls + Send + 'static,
        find_site: impl Fn(&App) -> Option<Arc<str>> + Send + 'static,
        stopped: impl FnOnce() + Send + 'static,
    ) -> Option<CallWatch> {
        if !self.lock().flow.follows_calls() {
            return None;
        }
        let (stop_naming, naming) = self
            .clone()
            .spawn_naming(capture_end.clone(), FIND_SITE_AGAIN, find_site)
            .unzip();
        let control = self.clone();
        let spawned = thread::Builder::new()
            .name("aria-call-watch".into())
            .spawn(move || {
                self.look_until(&capture_end, seen);
                drop(stop_naming);
                // Alerts still suppress other calls until the tap lets go.
                capture_end.wait();
                stopped();
            })
            .inspect_err(|error| {
                tracing::warn!(error = %error_chain(error), "a session can't follow its call");
                control.change(|flow| *flow = SessionFlow::hearing_everything());
            });
        Some(CallWatch {
            looks: spawned.ok(),
            naming,
        })
    }

    /// Names the call after the website that `find_site` tells, and asks until it
    /// does, ever later. An app that hangs can hold `find_site`
    /// up, so this has a thread of its own, which nobody waits for. It ends
    /// once the sender is gone.
    fn spawn_naming(
        self,
        capture_end: CaptureEnd,
        first: Duration,
        find_site: impl Fn(&App) -> Option<Arc<str>> + Send + 'static,
    ) -> Option<(mpsc::Sender<()>, JoinHandle<()>)> {
        let (stop, stopped) = mpsc::channel();
        let name_call = move || {
            let mut waits = SiteWaits::starting_with(first);
            let mut wait = waits.next_wait();
            while stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout) {
                let call = {
                    let announced = self.lock();
                    if self.is_stopping(&capture_end) || announced.flow.has_call_site() {
                        return;
                    }
                    announced.flow.call_without_site().cloned()
                };
                let Some(app) = call else {
                    continue;
                };
                wait = waits.next_wait();
                if let Some(site) = find_site(&app) {
                    self.observe(&capture_end, |flow| {
                        flow.set_call_site(Instant::now(), &site);
                    });
                    return;
                }
            }
        };
        thread::Builder::new()
            .name("aria-call-name".into())
            .spawn(name_call)
            .inspect_err(|error| {
                tracing::warn!(error = %error_chain(error), "a session's call keeps its app's name");
            })
            .ok()
            .map(|thread| (stop, thread))
    }

    pub(super) fn look(
        &self,
        capture_end: &CaptureEnd,
        now: Instant,
        asleep: Duration,
        apps: Option<&[AppAudio]>,
        sound: &Sound,
        seen: SeenCalls,
    ) {
        self.observe(capture_end, |flow| {
            flow.look(now, asleep, apps, sound, seen);
        });
    }

    fn look_until(&self, capture_end: &CaptureEnd, seen: impl Fn(Instant) -> SeenCalls) {
        let mut was_readable = true;
        while !self.is_stopping(capture_end) {
            let apps = app_audio::in_use();
            if self.is_stopping(capture_end) {
                break;
            }
            if let Err(error) = &apps
                && was_readable
            {
                tracing::warn!(error = %error_chain(error), "a session can't see which apps use audio");
            }
            was_readable = apps.is_ok();
            let now = Instant::now();
            // Asked before the flow is locked. Whoever decides on alerts looks
            // at the flow.
            let seen = seen(now);
            if self.is_stopping(capture_end) {
                break;
            }
            self.look(
                capture_end,
                now,
                power::time_asleep(),
                apps.as_deref().ok(),
                &self.0.gate.sound(),
                seen,
            );
            if !self.is_stopping(capture_end) {
                thread::park_timeout(LOOK_EVERY);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Announced> {
        self.0.flow.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn shown(microphone: MicrophoneState) -> &'static str {
    match microphone {
        MicrophoneState::Unavailable => "unavailable",
        MicrophoneState::Off => "off",
        MicrophoneState::Waiting => "waiting",
        MicrophoneState::On => "on",
        MicrophoneState::Failing => "failing",
    }
}

pub(super) struct CallWatch {
    looks: Option<JoinHandle<()>>,
    naming: Option<JoinHandle<()>>,
}

impl CallWatch {
    pub(super) fn wake(&self) {
        if let Some(watch) = &self.looks {
            watch.thread().unpark();
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        self.looks.as_ref().is_none_or(JoinHandle::is_finished)
            && self.naming.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for CallWatch {
    fn drop(&mut self) {
        // Neither Core Audio nor a browser lookup can hold up shutdown.
        for worker in [self.looks.take(), self.naming.take()]
            .into_iter()
            .flatten()
        {
            if worker.is_finished() && worker.join().is_err() {
                tracing::error!("following a session's call panicked");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use aria_voice::system_transcription::{Hears, SessionStage};

    use super::super::events::{SessionEvent, SessionEventEmitter};
    use super::*;
    use crate::daemon::log::testing::CapturedLogs;

    fn app() -> App {
        App {
            id: "us.zoom.xos".into(),
            name: "Zoom".into(),
        }
    }

    fn in_call() -> AppAudio {
        AppAudio {
            app: app(),
            plays: true,
            records: true,
        }
    }

    const SOON: Duration = Duration::from_millis(5);
    const LONG: Duration = Duration::from_secs(10);

    fn follow_call(control: &FlowControl) {
        let asleep = power::time_asleep();
        control.look(
            &CaptureEnd::default(),
            Instant::now(),
            asleep,
            Some(&[in_call()]),
            &Sound::default(),
            SeenCalls::default(),
        );
        assert_eq!(control.call(), Some(app()));
    }

    fn next_named(sent: &mpsc::Receiver<FlowSnapshot>, name: &str) -> FlowSnapshot {
        loop {
            let flow = sent.recv_timeout(LONG).unwrap();
            if flow.call.as_deref() == Some(name) {
                return flow;
            }
        }
    }

    fn control() -> (FlowControl, Stopper, mpsc::Receiver<FlowSnapshot>) {
        let (send, sent) = mpsc::channel();
        let forward = SessionEventEmitter::forwarded_by(move |event| {
            if let SessionEvent::Stage(SessionStage {
                session_id,
                stage: SystemTranscriptionStage::FlowChanged(flow),
            }) = event
            {
                assert_eq!(flow.session_id, session_id);
                let _ = send.send(flow);
            }
        });
        let events = SessionEvents::new("s".into(), forward);
        events.emit(SystemTranscriptionStage::Started {
            transcript: Arc::from(std::path::Path::new("/tmp/transcript.txt")),
            speaker_model: aria_voice::system_transcription::SpeakerModel::Installed,
        });
        let flow = SessionFlow::following(app(), power::time_asleep());
        let gate = AudioGate::new(flow.listen(), true);
        let stopper = Stopper::new();
        let control = FlowControl::new(flow, gate, stopper.clone(), events);
        (control, stopper, sent)
    }

    #[test]
    fn a_change_reaches_the_capture_and_the_followers_once() {
        let (control, stopper, sent) = control();
        assert!(!sent.recv().unwrap().is_paused);

        control.pause().unwrap();
        control.pause().unwrap();
        assert_eq!(control.0.gate.listen(), None);
        assert!(sent.recv().unwrap().is_paused);

        control.go_on().unwrap();
        assert_eq!(
            control.0.gate.listen().map(|listen| listen.hears),
            Some(Hears::App(app().id))
        );
        assert!(!sent.recv().unwrap().is_paused);
        assert!(sent.try_recv().is_err());
        assert!(!stopper.is_stopped());
    }

    #[test]
    fn the_log_tells_each_change_of_the_microphone_and_never_the_app() {
        let (control, _, _) = control();
        let logs = CapturedLogs::start();
        follow_call(&control);
        follow_call(&control);
        control.set_microphone(false).unwrap();

        let log = logs.text();
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines[0].contains("microphone=\"on\" after_seconds=0"));
        assert!(lines[1].contains("microphone=\"off\" after_seconds=0"));
        assert!(!log.to_lowercase().contains("zoom"));
    }

    #[test]
    fn a_snapshot_has_what_the_capture_says_now() {
        let (control, _, _) = control();
        assert!(!control.snapshot().has_microphone_audio);

        control.0.gate.set_microphone_recorded(true);

        assert!(control.snapshot().has_microphone_audio);
    }

    #[test]
    fn it_tells_when_it_no_longer_looks_at_the_apps() {
        let (control, _, _) = control();
        let (tell, told) = mpsc::channel();

        let _watch = control.watch(
            CaptureEnd::ended(),
            |_| SeenCalls::default(),
            |_| None,
            move || tell.send(()).unwrap(),
        );

        told.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    #[test]
    fn a_stop_stops_looking_but_wakes_alerts_only_when_capture_ends() {
        let (control, stopper, _) = control();
        let capture_end = CaptureEnd::default();
        stopper.stop();
        let (looking, looked) = mpsc::channel::<()>();
        let (tell, told) = mpsc::channel();
        let ended = capture_end.clone();
        let _watch = control.watch(
            capture_end.clone(),
            move |_| {
                looking.send(()).unwrap();
                SeenCalls::default()
            },
            |_| None,
            move || tell.send(ended.has_come()).unwrap(),
        );

        assert_eq!(
            looked.recv_timeout(LONG),
            Err(RecvTimeoutError::Disconnected)
        );
        let early = told.recv_timeout(20 * SOON);
        capture_end.set();

        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        assert!(told.recv_timeout(LONG).unwrap());
    }

    #[test]
    fn a_look_that_returns_after_stop_cannot_turn_a_recording_into_a_call() {
        for stopped in [true, false] {
            let (control, stopper, _) = control();
            let capture_end = CaptureEnd::default();
            let now = Instant::now();
            if stopped {
                stopper.stop();
            } else {
                capture_end.set();
            }
            control.look(
                &capture_end,
                now,
                power::time_asleep(),
                Some(&[in_call()]),
                &Sound::default(),
                SeenCalls::default(),
            );
            assert_eq!(control.call_name(), None);
        }
    }

    #[test]
    fn a_call_that_ends_stops_the_capture() {
        let (control, stopper, _) = control();
        let now = Instant::now();
        for (after, apps) in [(0, vec![in_call()]), (1, Vec::new()), (6, Vec::new())] {
            control.look(
                &CaptureEnd::default(),
                now + Duration::from_secs(after),
                power::time_asleep(),
                Some(&apps),
                &Sound::default(),
                SeenCalls::default(),
            );
        }

        assert!(stopper.is_stopped());
        assert_eq!(control.end(), Some(StopReason::CallEnded));
    }

    #[test]
    fn it_looks_for_the_calls_site_until_it_finds_one() {
        let (control, _, sent) = control();
        let (tell, asked) = mpsc::channel();
        let times = AtomicUsize::new(0);
        let naming = control
            .clone()
            .spawn_naming(CaptureEnd::default(), SOON, move |app: &App| {
                tell.send(app.clone()).unwrap();
                (times.fetch_add(1, Ordering::Relaxed) == 2).then(|| "Google Meet".into())
            });
        let early = asked.recv_timeout(20 * SOON);
        assert_eq!(early, Err(RecvTimeoutError::Timeout), "no call yet");

        follow_call(&control);
        next_named(&sent, "Zoom");
        let named = next_named(&sent, "Google Meet");

        assert_eq!(named.app.as_deref(), Some("Zoom"), "what it hears");
        assert_eq!(control.call(), Some(app()), "for what is per app");
        assert_eq!(control.call_name().as_deref(), Some("Google Meet"));
        assert_eq!(asked.iter().collect::<Vec<_>>(), vec![app(); 3]);
        drop(naming);
    }

    #[test]
    fn a_stop_prevents_the_next_site_lookup_before_capture_ends() {
        let (control, stopper, _) = control();
        follow_call(&control);
        stopper.stop();
        let (tell, asked) = mpsc::channel();
        let (_stop, naming) = control
            .spawn_naming(CaptureEnd::default(), SOON, move |_| {
                tell.send(()).unwrap();
                Some("Meet".into())
            })
            .unwrap();
        naming.join().unwrap();
        assert_eq!(asked.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn a_call_without_a_site_is_asked_about_ever_later() {
        let (control, _, _) = control();
        let asked = Arc::new(AtomicUsize::new(0));
        let naming = control.clone().spawn_naming(CaptureEnd::default(), SOON, {
            let asked = Arc::clone(&asked);
            move |_: &App| {
                asked.fetch_add(1, Ordering::Relaxed);
                None
            }
        });
        follow_call(&control);
        thread::sleep(80 * SOON);
        drop(naming);

        // After 1, 2, 4, 8, 10, 10, ... times `SOON`.
        let asked = asked.load(Ordering::Relaxed);
        assert!((2..=11).contains(&asked), "{asked}");
    }

    #[test]
    fn an_app_that_hangs_delays_neither_a_change_nor_the_end() {
        let (control, _, sent) = control();
        let capture_end = CaptureEnd::default();
        let (tell, asked) = mpsc::channel();
        let (answer, answered) = mpsc::channel();
        let naming = control
            .clone()
            .spawn_naming(capture_end.clone(), SOON, move |_: &App| {
                tell.send(()).unwrap();
                answered.recv().unwrap()
            });
        follow_call(&control);
        asked.recv_timeout(LONG).unwrap();

        control.pause().unwrap();
        assert_eq!(control.0.gate.listen(), None);
        capture_end.set();
        drop(naming);
        assert_eq!(control.call_name().as_deref(), Some("Zoom"));

        answer.send(Some("Google Meet".into())).unwrap();
        assert!(asked.recv_timeout(LONG).is_err(), "its thread ends");
        assert_eq!(control.call_name().as_deref(), Some("Zoom"), "too late");
        assert!(
            sent.try_iter()
                .all(|flow| flow.call.as_deref() != Some("Google Meet"))
        );
    }
}
