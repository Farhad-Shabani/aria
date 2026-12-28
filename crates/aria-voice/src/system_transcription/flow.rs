//! What a running session may hear, and what it waits for.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_platform::app_audio::{App, AppAudio};
use aria_settings::rpc::RpcErrorCode;

use super::alerts::{AlertedCall, SeenCalls};
use super::calls::CallTracker;
use super::event::StopReason;
use super::openings::Microphone;
use super::session::AUTO_STOP;
use super::tap::{AudioGate, Hears, Listen, SLEPT, Sound};

/// Decides what a session may hear. Nothing is heard unless it says so.
pub struct SessionFlow {
    /// `None` for a session that hears everything and asks nothing.
    tracker: Option<CallTracker>,
    /// The website the call is on. A session follows at most one call.
    call_site: Option<Arc<str>>,
    /// As of the last look.
    seen: SeenCalls,
    is_paused: bool,
    /// The machine slept, and nobody said yet that the session goes on.
    has_slept: bool,
    has_microphone: bool,
    /// `None` until the person turns it on or off.
    wants_microphone: Option<bool>,
    /// The machine's total time asleep, as of the last look.
    asleep: Duration,
    question: Option<Question>,
    questions_asked: u32,
    /// Since when only a question keeps the session from hearing.
    held_since: Option<Instant>,
    end: Option<StopReason>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: u32,
    pub kind: QuestionKind,
    /// The name of the call it is about: its website's, or its app's.
    pub call: Option<Arc<str>>,
    pub can_continue: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuestionKind {
    /// The call may be over. The session goes on hearing meanwhile.
    CallOver,
    AnotherCall,
    Slept,
}

impl QuestionKind {
    /// Whether the session hears nothing until the answer.
    pub fn holds(self) -> bool {
        match self {
            Self::CallOver => false,
            Self::AnotherCall | Self::Slept => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Go on with what the session follows.
    Continue,
    /// End this session, and start one for the other call.
    StartNew,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answered {
    Nothing,
    /// A new session starts, for this app's call when Aria knows the app.
    StartsNew(Option<App>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MicrophoneState {
    /// This session never uses it.
    #[default]
    Unavailable,
    Off,
    /// It hears, and nothing is kept until a call is heard.
    Waiting,
    On,
    /// It should be on, and can't be opened. Aria goes on trying.
    Failing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowSnapshot {
    pub session_id: Arc<str>,
    /// The name of the app that is heard alone. `None` while everything is.
    pub app: Option<Arc<str>>,
    /// The name of the call it follows, also while other apps are heard beside
    /// it: its website's, or its app's.
    pub call: Option<Arc<str>>,
    /// While the session hears nothing, this is what the microphone does once
    /// it goes on.
    pub microphone: MicrophoneState,
    pub has_microphone_audio: bool,
    /// It can't read which apps use audio, so it can't tell a call.
    pub is_blind: bool,
    pub is_mac_audio_failing: bool,
    pub is_paused: bool,
    pub question: Option<Question>,
    /// It hears no more, and writes its last words.
    pub has_ended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FlowError {
    #[error("that session, question, or call is no longer the current one")]
    Changed,
    #[error("that isn't an answer to this question")]
    NotAnAnswer,
    #[error("this session can't record the microphone")]
    NoMicrophone,
}

impl From<&FlowError> for RpcErrorCode {
    fn from(error: &FlowError) -> Self {
        match error {
            FlowError::Changed => Self::SessionChanged,
            FlowError::NotAnAnswer => Self::InvalidRequest,
            FlowError::NoMicrophone => Self::Unsupported,
        }
    }
}

impl SessionFlow {
    pub fn hearing_everything() -> Self {
        Self::new(None, Duration::ZERO)
    }

    /// `asleep` is how long the machine has slept so far.
    pub fn following_calls(asleep: Duration) -> Self {
        Self::new(Some(CallTracker::new()), asleep)
    }

    pub fn alerted(call: AlertedCall, asleep: Duration) -> Self {
        Self::new(Some(CallTracker::alerted(call)), asleep)
    }

    pub fn following(app: App, asleep: Duration) -> Self {
        Self::new(Some(CallTracker::following(app)), asleep)
    }

    pub fn has_microphone(&self) -> bool {
        self.has_microphone
    }

    pub fn without_microphone(self) -> Self {
        Self {
            has_microphone: false,
            ..self
        }
    }

    fn new(tracker: Option<CallTracker>, asleep: Duration) -> Self {
        let follows_calls = tracker.is_some();
        Self {
            tracker,
            call_site: None,
            seen: SeenCalls::default(),
            is_paused: false,
            has_slept: false,
            has_microphone: follows_calls,
            wants_microphone: None,
            asleep,
            question: None,
            questions_asked: 0,
            held_since: None,
            end: None,
        }
    }

    /// `apps` is `None` when Aria can't read them. `seen` is
    /// [`CallAlerts::seen`](super::CallAlerts::seen) as of now.
    pub fn look(
        &mut self,
        now: Instant,
        asleep: Duration,
        apps: Option<&[AppAudio]>,
        sound: &Sound,
        seen: SeenCalls,
    ) {
        if self.end.is_some() {
            return;
        }
        if let Some(tracker) = &mut self.tracker {
            self.has_slept |= asleep.saturating_sub(self.asleep) >= SLEPT;
            self.asleep = asleep;
            tracker.look(now, apps, sound, seen.only.as_ref());
            self.seen = seen;
            if let Some(app) = self.call_without_site() {
                self.call_site = self.seen.site_of(app);
            }
        }
        self.settle(now);
    }

    pub fn pause(&mut self, now: Instant) -> Result<(), FlowError> {
        self.set_paused(now, true)
    }

    /// Ends a pause. A question still open keeps holding the session.
    pub fn go_on(&mut self, now: Instant) -> Result<(), FlowError> {
        self.set_paused(now, false)
    }

    fn set_paused(&mut self, now: Instant, is_paused: bool) -> Result<(), FlowError> {
        if self.end.is_some() {
            return Err(FlowError::Changed);
        }
        self.is_paused = is_paused;
        self.settle(now);
        Ok(())
    }

    pub fn answer(
        &mut self,
        now: Instant,
        question: u32,
        answer: Answer,
    ) -> Result<Answered, FlowError> {
        if self.end.is_some() {
            return Err(FlowError::Changed);
        }
        let question = self
            .question
            .take_if(|open| open.id == question)
            .ok_or(FlowError::Changed)?;
        let answered = match (answer, question.kind) {
            (Answer::Continue, _) if question.can_continue => {
                self.go_on_after(now, question.kind);
                Answered::Nothing
            }
            (Answer::StartNew, kind) if kind.holds() => {
                let another = self
                    .tracker
                    .as_ref()
                    .and_then(|tracker| tracker.another(now))
                    .map(|another| another.app.clone());
                self.end = Some(StopReason::Asked);
                Answered::StartsNew(another)
            }
            (Answer::End, _) => {
                self.end = Some(StopReason::Asked);
                Answered::Nothing
            }
            (Answer::Continue | Answer::StartNew, _) => {
                self.question = Some(question);
                return Err(FlowError::NotAnAnswer);
            }
        };
        self.settle(now);
        Ok(answered)
    }

    /// `None` while the session may hear nothing.
    pub fn listen(&self) -> Option<Listen> {
        if self.end.is_some() || self.is_paused || self.is_held() {
            return None;
        }
        Some(match &self.tracker {
            Some(tracker) => tracker.listen(),
            None => Listen {
                hears: Hears::Everything,
                probe: None,
            },
        })
    }

    pub fn microphone(&self) -> Microphone {
        if self.end.is_some() {
            return Microphone::Closed;
        }
        match self.wanted_microphone() {
            Microphone::Held | Microphone::Open | Microphone::OpenSince(_)
                if self.listen().is_none() =>
            {
                Microphone::Paused
            }
            wanted => wanted,
        }
    }

    /// What the microphone may do once nothing keeps the session from hearing.
    fn wanted_microphone(&self) -> Microphone {
        if !self.has_microphone {
            return Microphone::Closed;
        }
        match self.wants_microphone {
            Some(true) => Microphone::Open,
            Some(false) => Microphone::Closed,
            None => self
                .tracker
                .as_ref()
                .map_or(Microphone::Closed, CallTracker::microphone),
        }
    }

    /// The person's choice, which holds for the rest of the session.
    pub fn set_microphone(&mut self, is_wanted: bool) -> Result<(), FlowError> {
        if self.end.is_some() {
            return Err(FlowError::Changed);
        }
        if !self.has_microphone {
            return Err(FlowError::NoMicrophone);
        }
        self.wants_microphone = Some(is_wanted);
        Ok(())
    }

    fn is_held(&self) -> bool {
        self.question.as_ref().is_some_and(|open| open.kind.holds())
    }

    pub fn end(&self) -> Option<StopReason> {
        self.end
    }

    pub fn follows_calls(&self) -> bool {
        self.tracker.is_some()
    }

    /// The app whose call this follows, heard alone or not.
    pub fn call(&self) -> Option<&App> {
        self.tracker.as_ref().and_then(CallTracker::call)
    }

    /// The app whose call this follows, until the call has a website's name.
    pub fn call_without_site(&self) -> Option<&App> {
        self.call().filter(|_| self.call_site.is_none())
    }

    pub fn has_call_site(&self) -> bool {
        self.call_site.is_some()
    }

    /// Names the call after the website it is on, for as long as it lasts.
    pub fn set_call_site(&mut self, now: Instant, site: &str) {
        if self.end.is_none() && self.call_without_site().is_some() {
            self.call_site = Some(Arc::from(site));
            self.settle(now);
        }
    }

    fn call_name(&self) -> Option<Arc<str>> {
        if let Some(app) = self.call() {
            return Some(self.call_site.clone().unwrap_or_else(|| name_of(app)));
        }
        let chosen = self.tracker.as_ref()?.chosen()?;
        Some(chosen.site.clone().unwrap_or_else(|| name_of(&chosen.app)))
    }

    fn followed(&self) -> Option<&App> {
        self.tracker.as_ref().and_then(CallTracker::followed)
    }

    /// `gate` is the one the session's capture listens through.
    pub fn snapshot(&self, session_id: &Arc<str>, gate: &AudioGate) -> FlowSnapshot {
        let microphone = match self.wanted_microphone() {
            _ if !self.has_microphone => MicrophoneState::Unavailable,
            Microphone::Closed => MicrophoneState::Off,
            _ if gate.is_microphone_failing() => MicrophoneState::Failing,
            // The call's app stopped both for a moment.
            Microphone::Held if self.call().is_some() => MicrophoneState::On,
            Microphone::Held | Microphone::Paused => MicrophoneState::Waiting,
            Microphone::Open | Microphone::OpenSince(_) => MicrophoneState::On,
        };
        FlowSnapshot {
            session_id: Arc::clone(session_id),
            app: self.followed().map(name_of),
            call: self.call_name(),
            microphone,
            has_microphone_audio: gate.has_microphone_audio(),
            is_blind: self.tracker.as_ref().is_some_and(CallTracker::is_blind),
            is_mac_audio_failing: gate.is_mac_audio_failing() && self.end.is_none(),
            is_paused: self.is_paused,
            question: self.question.clone(),
            has_ended: self.end.is_some(),
        }
    }

    fn go_on_after(&mut self, now: Instant, asked: QuestionKind) {
        let Some(tracker) = &mut self.tracker else {
            return;
        };
        match asked {
            QuestionKind::CallOver => tracker.go_on(now),
            QuestionKind::AnotherCall => {
                tracker.keep();
                // Choosing the first call says that it goes on, too.
                self.has_slept = false;
            }
            QuestionKind::Slept => self.has_slept = false,
        }
    }

    fn settle(&mut self, now: Instant) {
        let Some(tracker) = self.tracker.as_ref().filter(|_| self.end.is_none()) else {
            return;
        };
        let another = tracker.another(now);
        // A silent app that did both for a moment may have been no call.
        let is_a_call = tracker.is_proven() || self.call_site.is_some();
        if another.is_none() && is_a_call && tracker.has_ended(now) {
            self.end = Some(StopReason::CallEnded);
            self.question = None;
            return;
        }
        let asks = if let Some(another) = another {
            Some((
                QuestionKind::AnotherCall,
                Some(
                    self.seen
                        .site_of(another.app)
                        .unwrap_or_else(|| name_of(another.app)),
                ),
                another.can_keep,
            ))
        } else if self.has_slept {
            Some((QuestionKind::Slept, self.call_name(), true))
        } else if tracker.may_be_over(now) {
            Some((QuestionKind::CallOver, self.call_name(), true))
        } else {
            None
        };
        self.question = asks.map(|(kind, call, can_continue)| {
            // Only another call can give way to a third one. The followed call
            // stays the same, also once its name is found.
            let is_same = |open: &Question| {
                open.kind == kind && (kind != QuestionKind::AnotherCall || open.call == call)
            };
            let id = match self.question.take() {
                Some(open) if is_same(&open) => open.id,
                _ => {
                    self.questions_asked += 1;
                    self.questions_asked
                }
            };
            Question {
                id,
                kind,
                call,
                can_continue,
            }
        });
        if !self.is_held() || self.is_paused {
            self.held_since = None;
        } else if now.duration_since(*self.held_since.get_or_insert(now)) >= AUTO_STOP {
            self.end = Some(StopReason::Unanswered);
            self.question = None;
        }
    }
}

fn name_of(app: &App) -> Arc<str> {
    Arc::from(app.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::super::calls::tests::{LOOK, app, audio, hear};
    use super::*;

    const ZOOM: &str = "us.zoom.xos";
    const FACETIME: &str = "com.apple.FaceTime";

    struct Shown {
        flow: SessionFlow,
        gate: AudioGate,
        now: Instant,
        asleep: Duration,
        sound: Sound,
    }

    impl Shown {
        fn new() -> Self {
            Self {
                flow: SessionFlow::following_calls(Duration::ZERO),
                gate: AudioGate::new(None, true),
                now: Instant::now(),
                asleep: Duration::ZERO,
                sound: Sound::default(),
            }
        }

        fn in_a_call() -> Self {
            let mut shown = Self::new();
            shown.for_seconds(30, &[call(ZOOM)]);
            assert_eq!(shown.hears(), zoom());
            shown
        }

        /// Every app that plays makes a sound.
        fn for_seconds(&mut self, seconds: u32, apps: &[AppAudio]) {
            self.for_looks(seconds * 5, apps);
        }

        fn for_looks(&mut self, looks: u32, apps: &[AppAudio]) {
            let sounding: Vec<_> = apps
                .iter()
                .filter(|audio| audio.plays)
                .map(|audio| audio.app.id.as_str())
                .collect();
            for _ in 0..looks {
                self.now += LOOK;
                self.flow.look(
                    self.now,
                    self.asleep,
                    Some(apps),
                    &self.sound,
                    SeenCalls::default(),
                );
                let listen = self.flow.listen();
                hear(&mut self.sound, listen.as_ref(), &sounding);
            }
        }

        fn snapshot(&self) -> FlowSnapshot {
            self.flow.snapshot(&Arc::from("s"), &self.gate)
        }

        fn hears(&self) -> Option<Hears> {
            self.flow.listen().map(|listen| listen.hears)
        }

        fn sleep(&mut self) {
            self.asleep += Duration::from_secs(3_600);
        }

        fn asks(&self) -> Option<(QuestionKind, bool)> {
            let open = self.flow.question.as_ref()?;
            Some((open.kind, open.can_continue))
        }

        fn answer(&mut self, answer: Answer) -> Result<Answered, FlowError> {
            let id = self.flow.question.as_ref().unwrap().id;
            self.flow.answer(self.now, id, answer)
        }
    }

    fn call(id: &str) -> AppAudio {
        audio(id, true, true)
    }

    fn zoom() -> Option<Hears> {
        Some(Hears::App(ZOOM.to_owned()))
    }

    #[test]
    fn a_chosen_call_has_its_name_before_it_is_followed_and_keeps_it() {
        let mut shown = Shown::new();
        let chosen = |site: Option<&str>| AlertedCall {
            app: app(ZOOM),
            site: site.map(Arc::from),
            lets_go: Default::default(),
        };
        shown.flow = SessionFlow::alerted(chosen(None), Duration::ZERO);
        assert_eq!(shown.snapshot().call.as_deref(), Some(ZOOM), "no site");
        shown.flow = SessionFlow::alerted(chosen(Some("Google Meet")), Duration::ZERO);
        for _ in 0..25 {
            assert_eq!(shown.snapshot().call.as_deref(), Some("Google Meet"));
            shown.now += LOOK;
            let seen = SeenCalls {
                only: Some(chosen(Some("Google Meet"))),
                sites: vec![(ZOOM.to_owned(), Arc::from("Google Meet"))],
            };
            let apps = [call(ZOOM)];
            shown
                .flow
                .look(shown.now, shown.asleep, Some(&apps), &shown.sound, seen);
        }
        assert!(shown.flow.call().is_some());
    }

    #[test]
    fn the_question_about_another_call_names_its_site() {
        let mut shown = Shown::in_a_call();
        let apps = [call(ZOOM), call(FACETIME)];
        for _ in 0..45 {
            shown.now += LOOK;
            let seen = SeenCalls {
                only: None,
                sites: vec![(FACETIME.to_owned(), Arc::from("Google Meet"))],
            };
            shown
                .flow
                .look(shown.now, shown.asleep, Some(&apps), &shown.sound, seen);
            let listen = shown.flow.listen();
            hear(&mut shown.sound, listen.as_ref(), &[ZOOM, FACETIME]);
        }
        let question = shown.snapshot().question.unwrap();
        assert_eq!(question.kind, QuestionKind::AnotherCall);
        assert_eq!(question.call.as_deref(), Some("Google Meet"));
    }

    #[test]
    fn a_single_missed_look_keeps_the_first_call_and_its_held_microphone_audio() {
        let brave = "com.brave.Browser";
        let playing = [audio(brave, true, false)];
        let both = [call(brave)];
        let mut shown = Shown::new();
        shown.for_looks(16, &playing);
        shown.for_looks(11, &both);
        assert_eq!(shown.flow.microphone(), Microphone::Held);

        shown.for_looks(1, &playing);
        assert_eq!(shown.flow.microphone(), Microphone::Held);
        shown.for_seconds(10, &both);
        assert_eq!(shown.asks(), None);
        assert_eq!(shown.flow.call(), Some(&app(brave)));
        assert_eq!(shown.flow.microphone(), Microphone::Open);
    }

    #[test]
    fn playback_alone_cannot_prove_a_call_during_settling() {
        let brave = "com.brave.Browser";
        let mut shown = Shown::new();
        shown.for_looks(11, &[call(brave)]);
        shown.for_seconds(3, &[audio(brave, true, false)]);
        assert_eq!(shown.flow.call(), None);
        shown.for_seconds(2, &[audio(brave, true, false)]);
        assert_eq!(shown.flow.microphone(), Microphone::Closed);
    }

    #[test]
    fn a_single_glimpse_of_zoom_neither_starts_a_call_nor_ends_the_session() {
        let mut shown = Shown::new();
        shown.flow.look(
            shown.now,
            shown.asleep,
            Some(&[call(ZOOM)]),
            &shown.sound,
            SeenCalls::default(),
        );

        shown.for_seconds(3, &[]);
        assert_eq!(shown.flow.call(), None);
        assert_eq!(shown.flow.microphone(), Microphone::Closed);
        shown.for_seconds(6, &[]);
        assert_eq!(shown.flow.end(), None);
        assert_eq!(shown.hears(), Some(Hears::Everything));
    }

    #[test]
    fn a_call_is_heard_alone_until_it_ends() {
        let mut shown = Shown::in_a_call();
        assert_eq!(shown.hears(), zoom());

        shown.for_seconds(5, &[]);

        assert_eq!(shown.flow.end(), Some(StopReason::CallEnded));
        assert_eq!(shown.hears(), None);
        assert_eq!(shown.flow.pause(shown.now), Err(FlowError::Changed));
        assert!(shown.snapshot().has_ended);
    }

    #[test]
    fn another_call_that_is_gone_again_lets_the_first_go_on() {
        let mut shown = Shown::in_a_call();
        shown.for_seconds(9, &[call(ZOOM), call(FACETIME)]);
        assert_eq!(shown.hears(), None);

        shown.for_seconds(3, &[call(ZOOM)]);
        assert_eq!(shown.hears(), None, "a mute there is no end");
        shown.for_seconds(2, &[call(ZOOM)]);

        assert_eq!(shown.asks(), None);
        assert_eq!(shown.hears(), zoom());
    }

    #[test]
    fn a_session_nobody_answers_for_hears_everything_and_never_asks() {
        let mut shown = Shown::in_a_call();
        shown.flow = SessionFlow::hearing_everything();
        shown.for_seconds(10, &[call(ZOOM)]);
        shown.sleep();
        shown.for_seconds(10, &[call(ZOOM), call(FACETIME)]);
        shown.for_seconds(10, &[]);

        assert_eq!(shown.hears(), Some(Hears::Everything));
        assert_eq!(shown.asks(), None);
        assert_eq!(shown.flow.end(), None);

        shown.flow.pause(shown.now).unwrap();
        assert_eq!(shown.hears(), None);
    }

    #[test]
    fn the_persons_choice_about_the_microphone_outlasts_what_the_call_does() {
        let mut shown = Shown::in_a_call();
        assert_eq!(shown.flow.microphone(), Microphone::Open);
        shown.flow.pause(shown.now).unwrap();
        assert_eq!(shown.flow.microphone(), Microphone::Paused);
        let snapshot = shown.snapshot();
        assert_eq!(snapshot.microphone, MicrophoneState::On, "it comes back");
        shown.flow.go_on(shown.now).unwrap();

        shown.flow.set_microphone(false).unwrap();
        shown.for_seconds(5, &[audio(ZOOM, true, false)]);
        shown.for_seconds(5, &[call(ZOOM)]);
        assert_eq!(shown.flow.microphone(), Microphone::Closed);

        shown.flow.set_microphone(true).unwrap();
        shown.for_seconds(3, &[]);
        assert_eq!(shown.flow.microphone(), Microphone::Open);
        shown.for_seconds(9, &[call(ZOOM), call(FACETIME)]);
        assert!(shown.asks().is_some());
        assert_eq!(shown.flow.microphone(), Microphone::Paused);
        shown.flow.set_microphone(false).unwrap();
        assert_eq!(shown.flow.microphone(), Microphone::Closed);
    }

    #[test]
    fn a_session_nobody_watches_never_opens_the_microphone() {
        for mut flow in [
            SessionFlow::hearing_everything(),
            SessionFlow::following_calls(Duration::ZERO).without_microphone(),
        ] {
            assert_eq!(flow.set_microphone(true), Err(FlowError::NoMicrophone));
            assert_eq!(flow.microphone(), Microphone::Closed);
            let shown = flow.snapshot(&Arc::from("s"), &AudioGate::new(None, true));
            assert_eq!(shown.microphone, MicrophoneState::Unavailable);
        }
    }

    #[test]
    fn doubt_about_the_end_asks_and_goes_on_hearing() {
        let mut shown = Shown::in_a_call();
        shown.for_seconds(5, &[audio(ZOOM, true, false)]);
        assert_eq!(shown.asks(), Some((QuestionKind::CallOver, true)));
        assert_eq!(shown.hears(), zoom());
        assert_eq!(
            shown.answer(Answer::StartNew),
            Err(FlowError::NotAnAnswer),
            "there is no other call"
        );

        shown.answer(Answer::Continue).unwrap();
        shown.for_seconds(60, &[audio(ZOOM, true, false)]);
        assert_eq!(shown.asks(), None);
    }

    #[test]
    fn doubt_that_clears_up_closes_its_question() {
        let mut shown = Shown::in_a_call();
        shown.for_seconds(5, &[audio(ZOOM, true, false)]);
        let open = shown.flow.question.clone().unwrap();

        shown.for_seconds(1, &[call(ZOOM)]);

        assert_eq!(shown.asks(), None);
        assert_eq!(
            shown.flow.answer(shown.now, open.id, Answer::End),
            Err(FlowError::Changed)
        );
        assert_eq!(shown.flow.end(), None);
    }

    #[test]
    fn another_call_holds_the_session_until_the_answer() {
        for (answer, answered, end, hears) in [
            (Answer::Continue, Answered::Nothing, None, zoom()),
            (
                Answer::StartNew,
                Answered::StartsNew(Some(app(FACETIME))),
                Some(StopReason::Asked),
                None,
            ),
            (
                Answer::End,
                Answered::Nothing,
                Some(StopReason::Asked),
                None,
            ),
        ] {
            let mut shown = Shown::in_a_call();
            shown.for_seconds(9, &[call(ZOOM), call(FACETIME)]);
            assert_eq!(shown.asks(), Some((QuestionKind::AnotherCall, true)));
            assert_eq!(shown.hears(), None);

            assert_eq!(shown.answer(answer), Ok(answered));

            assert_eq!(shown.flow.end(), end);
            assert_eq!(shown.hears(), hears);
        }
    }

    #[test]
    fn a_first_call_that_ends_leaves_the_question_about_the_other() {
        let mut shown = Shown::in_a_call();
        shown.for_seconds(9, &[call(ZOOM), call(FACETIME)]);
        let asked = shown.flow.question.as_ref().unwrap().id;

        shown.for_seconds(6, &[call(FACETIME)]);

        assert_eq!(shown.asks(), Some((QuestionKind::AnotherCall, false)));
        assert_eq!(shown.flow.question.as_ref().unwrap().id, asked);
        assert_eq!(shown.answer(Answer::Continue), Err(FlowError::NotAnAnswer));

        shown.for_seconds(5, &[]);
        assert_eq!(shown.flow.end(), Some(StopReason::CallEnded));
    }

    #[test]
    fn sleep_asks_whatever_plays_and_a_new_look_does_not_answer() {
        for apps in [&[call(ZOOM)][..], &[]] {
            let mut shown = Shown::new();
            shown.for_seconds(30, apps);
            shown.sleep();
            shown.for_seconds(60, apps);
            assert_eq!(shown.asks(), Some((QuestionKind::Slept, true)));
            assert_eq!(shown.hears(), None);

            shown.answer(Answer::Continue).unwrap();
            assert!(shown.hears().is_some());
            shown.for_seconds(60, apps);
            assert_eq!(shown.asks(), None);
        }
    }

    #[test]
    fn a_pause_outlives_questions_and_their_answers() {
        let mut shown = Shown::in_a_call();
        shown.flow.pause(shown.now).unwrap();
        shown.sleep();
        shown.for_seconds(20 * 60, &[call(ZOOM)]);
        assert_eq!(shown.flow.end(), None, "only the person ends a pause");

        shown.answer(Answer::Continue).unwrap();
        assert_eq!(shown.hears(), None);
        shown.flow.go_on(shown.now).unwrap();
        assert_eq!(shown.hears(), zoom());
    }

    #[test]
    fn a_question_that_holds_the_session_ends_it_when_nobody_answers() {
        let mut shown = Shown::in_a_call();
        shown.sleep();
        shown.for_seconds(15 * 60 - 1, &[call(ZOOM)]);
        assert_eq!(shown.flow.end(), None);

        shown.for_seconds(2, &[call(ZOOM)]);
        assert_eq!(shown.flow.end(), Some(StopReason::Unanswered));
    }

    #[test]
    fn unreadable_apps_change_nothing() {
        let mut shown = Shown::in_a_call();
        for _ in 0..100 {
            shown.now += Duration::from_millis(200);
            shown.flow.look(
                shown.now,
                shown.asleep,
                None,
                &shown.sound,
                SeenCalls::default(),
            );
        }
        assert_eq!(shown.hears(), zoom());
        assert_eq!(shown.asks(), None);
    }

    #[test]
    fn a_calls_site_names_the_call_and_nothing_that_is_per_app() {
        const MEET: Option<&str> = Some("Google Meet");
        let mut shown = Shown::in_a_call();
        shown.for_seconds(5, &[audio(ZOOM, true, false)]);
        let open = shown.snapshot().question.unwrap();
        assert_eq!(open.call.as_deref(), Some(ZOOM));

        shown.flow.set_call_site(shown.now, "Google Meet");
        shown.flow.set_call_site(shown.now, "Zoom");

        let named = shown.snapshot();
        assert_eq!(named.call.as_deref(), MEET, "the first name stays");
        assert_eq!(named.app.as_deref(), Some(ZOOM));
        let question = named.question.unwrap();
        assert_eq!(question.call.as_deref(), MEET);
        assert_eq!(question.id, open.id, "it is the same question");

        shown.for_seconds(9, &[call(ZOOM), call(FACETIME)]);
        let another = shown.snapshot().question.unwrap();
        assert_eq!(another.kind, QuestionKind::AnotherCall);
        assert_eq!(another.call.as_deref(), Some(FACETIME));
        let Ok(Answered::StartsNew(Some(next))) = shown.answer(Answer::StartNew) else {
            panic!("the other call starts a session");
        };

        shown.flow = SessionFlow::following(next, shown.asleep);
        shown.for_seconds(1, &[call(FACETIME)]);
        assert_eq!(shown.snapshot().call.as_deref(), Some(FACETIME));
        assert_eq!(shown.flow.call_without_site(), Some(&app(FACETIME)));
    }

    #[test]
    fn a_session_without_a_call_takes_no_sites_name() {
        let mut shown = Shown::new();
        shown.for_seconds(1, &[]);
        shown.flow.set_call_site(shown.now, "Google Meet");
        shown.for_seconds(30, &[call(ZOOM)]);

        assert_eq!(shown.snapshot().call.as_deref(), Some(ZOOM));
    }

    #[test]
    fn a_snapshot_tells_that_a_side_cant_be_heard() {
        let mut shown = Shown::in_a_call();
        let lost = shown.now.checked_sub(Duration::from_secs(60)).unwrap();
        shown.gate.set_mac_audio_lost(Some(lost));
        shown.gate.set_microphone_failing(true);

        assert!(shown.snapshot().is_mac_audio_failing);
        assert_eq!(shown.snapshot().microphone, MicrophoneState::Failing);

        shown.flow.set_microphone(false).unwrap();
        assert_eq!(shown.snapshot().microphone, MicrophoneState::Off);
        shown.for_seconds(5, &[]);
        assert!(shown.snapshot().has_ended);
        assert!(!shown.snapshot().is_mac_audio_failing);
    }

    #[test]
    fn time_it_cant_read_the_apps_never_ends_a_call() {
        let blind = |shown: &mut Shown| {
            for _ in 0..50 {
                shown.now += LOOK;
                shown.flow.look(
                    shown.now,
                    shown.asleep,
                    None,
                    &shown.sound,
                    SeenCalls::default(),
                );
                assert_eq!(shown.flow.end(), None);
                assert_eq!(shown.asks(), None);
            }
        };
        let mut shown = Shown::in_a_call();
        shown.for_seconds(1, &[]);
        blind(&mut shown);
        shown.for_seconds(2, &[]);
        assert_eq!(shown.flow.end(), None, "it saw them gone for 3 seconds");
        shown.for_seconds(2, &[]);
        assert_eq!(shown.flow.end(), Some(StopReason::CallEnded));

        let mut shown = Shown::in_a_call();
        shown.for_seconds(1, &[]);
        blind(&mut shown);
        shown.for_seconds(10, &[call(ZOOM)]);
        assert_eq!(shown.hears(), zoom());
    }

    #[test]
    fn a_call_shows_before_it_is_heard_alone() {
        let shows = |shown: &Shown| {
            let snapshot = shown.snapshot();
            (snapshot.call.is_some(), snapshot.app.is_some())
        };
        let music = audio("com.apple.podcasts", true, false);
        let mut shown = Shown::new();
        shown.for_seconds(1, &[call(ZOOM), music.clone()]);
        assert_eq!(shows(&shown), (false, false));
        shown.for_seconds(29, &[call(ZOOM), music]);
        assert_eq!(shows(&shown), (true, false));
        shown.for_seconds(10, &[call(ZOOM)]);
        assert_eq!(shows(&shown), (true, true));
    }

    /// A small repeatable generator, so a failure names the run that hit it.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % sides
        }
    }

    /// What the person agreed to, worked out apart from the flow.
    #[derive(Default)]
    struct Agreed {
        is_paused: bool,
        has_slept: bool,
        /// The app that is heard. Another one needs an answer first.
        app: Option<String>,
    }

    #[test]
    fn no_order_of_events_lets_a_session_hear_what_nobody_agreed_to() {
        const APPS: [&str; 3] = [ZOOM, FACETIME, "com.brave.Browser"];
        let mut ended = 0;
        for run in 1..=300_u64 {
            let mut dice = Dice(run.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut shown = Shown::new();
            let mut agreed = Agreed::default();
            let mut apps = Vec::new();
            for step in 0..300 {
                let context = format!("run {run}, step {step}");
                let mut sleeps = false;
                match dice.roll(16) {
                    0 => {
                        shown.flow.pause(shown.now).unwrap();
                        agreed.is_paused = true;
                    }
                    1 | 2 => {
                        shown.flow.go_on(shown.now).unwrap();
                        agreed.is_paused = false;
                    }
                    3 => sleeps = true,
                    4 => {
                        let before = shown.hears();
                        let stale = shown.flow.questions_asked + 1;
                        let refused = shown.flow.answer(shown.now, stale, Answer::Continue);
                        assert_eq!(refused, Err(FlowError::Changed), "{context}");
                        assert_eq!(shown.hears(), before, "{context}");
                    }
                    5..=7 => {
                        if let Some(open) = shown.flow.question.clone() {
                            let answer = match dice.roll(6) {
                                0 => Answer::StartNew,
                                1 => Answer::End,
                                _ => Answer::Continue,
                            };
                            let answered = shown.flow.answer(shown.now, open.id, answer);
                            if answered.is_ok() && open.kind.holds() {
                                agreed.has_slept = false;
                                agreed.app = None;
                            }
                        }
                    }
                    8..=12 => {
                        apps = APPS
                            .iter()
                            .map(|id| audio(id, dice.roll(3) > 0, dice.roll(3) > 0))
                            .collect();
                    }
                    _ => {}
                }
                if sleeps {
                    shown.sleep();
                    agreed.has_slept = true;
                }
                shown.for_seconds(1 + dice.roll(7) as u32, &apps);

                let hears = shown.hears();
                if agreed.is_paused || agreed.has_slept || shown.flow.end().is_some() {
                    assert_eq!(hears, None, "{context}");
                }
                match (&agreed.app, hears) {
                    (_, None) | (None, Some(Hears::Everything)) => {}
                    (None, Some(Hears::App(app))) => agreed.app = Some(app),
                    (Some(app), Some(now)) => {
                        assert_eq!(now, Hears::App(app.clone()), "{context}");
                    }
                }
                if shown.flow.end().is_some() {
                    ended += 1;
                    assert_eq!(shown.flow.go_on(shown.now), Err(FlowError::Changed));
                    shown.flow = SessionFlow::following_calls(shown.asleep);
                    agreed = Agreed::default();
                }
            }
        }
        assert!(ended > 300, "too few sessions ended to tell: {ended}");
    }
}
