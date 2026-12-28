//! Tells from which apps play sound and use a microphone when a call begins,
//! may be over, or ends, and when another one is on.
//!
//! macOS says that an app plays even while its open stream is silent. So most
//! apps count as in a call only once their own sound was heard. The apps in
//! [`CALLS_ONLY`] and an alerted call need no such proof.

use std::time::{Duration, Instant};

use aria_platform::app_audio::{App, AppAudio};

use super::alerts::{AlertedCall, SETTLE};
use super::openings::Microphone;
use super::tap::{Hears, Listen, Sound};

/// How long an app plays and records before it can be a call.
const ANOTHER_CALL: Duration = Duration::from_secs(3);
/// How much of its own sound shows that an app is in a call. Notices and
/// chimes are shorter.
const PROOF: Duration = Duration::from_secs(5);
/// The silence that ends a run of sound, so that chimes don't add up.
const RUN_BREAK: Duration = Duration::from_secs(3);
/// A run this long is someone speaking. No chime lasts as long.
const SPOKEN_TURN: Duration = Duration::from_secs(3);
/// How much sound in such runs proves a call, as [`PROOF`] does in one run.
const PROOF_IN_TURNS: Duration = Duration::from_secs(8);
/// How long a silent app keeps the probe while others wait for it. One that is
/// silent this long only holds its streams open.
const TURN: Duration = Duration::from_secs(5);
/// The most a turn grows to. Turns grow because each one opens a tap.
const LONGEST_TURN: Duration = Duration::from_secs(30);
/// How much sound makes a silent app count, and how much longer than the call
/// the recording must sound before something else is playing. Two taps don't
/// hear at the same instant, and a click is nothing.
const ELSEWHERE: Duration = Duration::from_secs(1);
/// How long an app that only plays must be silent before Aria ignores its
/// stream. A webinar can be silent for a while.
const IDLE: Duration = Duration::from_secs(30);
/// How much sound shows that the session isn't about a call.
const NO_CALL: Duration = Duration::from_secs(5);
/// The same, while an app that may be in a call hasn't been heard yet.
const NO_CALL_BESIDE: Duration = Duration::from_secs(30);
/// How long every other call waits for the alerted one.
const AWAITED: Duration = Duration::from_secs(60);

/// Apps that hold one call at a time and nothing else that plays. When what
/// they play starts to use the microphone, it is still the same thing: a
/// webinar that calls on the person, or a call that stopped ringing.
const CALLS_ONLY: &[&str] = &["com.apple.FaceTime", "us.zoom.xos"];

pub(super) struct CallTracker {
    follows: Follows,
    /// Every app that plays and records, or did a moment ago, but the one
    /// followed.
    others: Vec<Other>,
    /// The app to probe, and since when.
    probing: Option<(String, Instant)>,
    recorded: Run,
    /// Whether a call that the next look finds counts as new. `false` passes
    /// over the ones already on.
    sees_new_calls: bool,
    /// On the clock of [`Self::seen_at`], as every time in here.
    looked: Option<Instant>,
    alerted: Option<Awaited>,
    /// Whether the apps couldn't be read at the last look.
    is_blind: bool,
    blind_for: Duration,
}

struct Awaited {
    call: AlertedCall,
    /// The first look that could read the apps.
    since: Option<Instant>,
    is_over: bool,
}

impl Awaited {
    fn is_waited_for(&self, now: Instant) -> bool {
        let is_new = |since| now.duration_since(since) < AWAITED;
        !self.is_over && self.since.is_none_or(is_new)
    }
}

enum Follows {
    Undecided,
    /// No call. `only` is the one app that played when that became clear, while
    /// it still plays.
    Everything {
        only: Option<Playing>,
    },
    /// One app alone, in no call yet.
    App {
        app: App,
        /// Whether the person wants its next call here.
        awaits_call: bool,
    },
    Call(Call),
}

struct Playing {
    app: App,
    seen: Instant,
}

struct Call {
    app: App,
    /// When its app began to play and record, for a call that was never heard.
    /// What the person said before isn't about it.
    kept_since: Option<Instant>,
    /// Its own sound proved it since.
    is_heard: bool,
    /// Whether only its app is heard. While something else plays, everything is
    /// heard, because the session may be about that.
    is_alone: bool,
    sound: Run,
    measured_since: Option<Instant>,
    /// The apps that play beside it and use no microphone.
    bystanders: Vec<Bystander>,
    /// Since when nothing else sounds beside it. A stream that stays silent
    /// counts as nothing.
    quiet_since: Option<Instant>,
    lacks: Option<(Lack, Instant)>,
    /// What the app may lack while the call goes on, as the person said.
    accepted: Vec<Lack>,
    /// The person said that the call goes on. Until its app does both again,
    /// the call never ends by itself.
    is_excused: bool,
}

struct Bystander {
    app: String,
    since: Instant,
    seen: Instant,
    given: Duration,
    /// How long it was measured and silent. `None` once it was heard.
    silent: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lack {
    Microphone,
    Sound,
    Both,
}

struct Other {
    app: App,
    since: Instant,
    seen: Instant,
    sound: Run,
    is_heard: bool,
    /// How long it had the probe, also while the tap was still opening.
    given: Duration,
    probed: Duration,
    /// It was on before the session settled on something, so the session may
    /// be about it.
    is_expected: bool,
    is_ignored: bool,
}

struct Turn<'a> {
    app: &'a str,
    given: Duration,
    since: Instant,
    keeps_probe: bool,
}

#[derive(Default)]
struct Run {
    lasted: Duration,
    /// How much sound the turns before this run had.
    in_turns: Duration,
    /// The running total as of the last look.
    total: Duration,
    rose: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Another<'a> {
    pub(super) app: &'a App,
    /// Whether the session can go on with what it follows and leave that call
    /// out.
    pub(super) can_keep: bool,
}

impl CallTracker {
    pub(super) fn new() -> Self {
        Self {
            follows: Follows::Undecided,
            others: Vec::new(),
            probing: None,
            recorded: Run::default(),
            sees_new_calls: true,
            looked: None,
            alerted: None,
            is_blind: false,
            blind_for: Duration::ZERO,
        }
    }

    /// Follows `call` once it lasts, heard or not. If it ends or takes too
    /// long, follows the first call it hears.
    pub(super) fn alerted(call: AlertedCall) -> Self {
        Self {
            alerted: Some(Awaited {
                call,
                since: None,
                is_over: false,
            }),
            ..Self::new()
        }
    }

    /// Hears `app` alone, and follows its next call. The person passed over
    /// the other calls that are on.
    pub(super) fn following(app: App) -> Self {
        Self {
            follows: Follows::App {
                app,
                awaits_call: true,
            },
            sees_new_calls: false,
            ..Self::new()
        }
    }

    /// `apps` is `None` when they can't be read. That time counts for nothing,
    /// and an alerted call opens no microphone meanwhile. Until this settles on
    /// something, `only_call` counts as a call without proof, unless the person
    /// chose a call.
    pub(super) fn look(
        &mut self,
        now: Instant,
        apps: Option<&[AppAudio]>,
        sound: &Sound,
        only_call: Option<&AlertedCall>,
    ) {
        if apps.is_some()
            && self.is_blind
            && let Some(looked) = self.looked
        {
            self.blind_for = now.duration_since(looked);
        }
        self.is_blind = apps.is_none();
        let now = self.seen_at(now);
        let Some(apps) = apps else {
            return;
        };
        if let Some(Awaited {
            call,
            since,
            is_over,
        }) = &mut self.alerted
        {
            since.get_or_insert(now);
            call.lets_go.see(now, &call.app, apps);
            *is_over |= call.lets_go.is_over(now);
        }
        self.see_others(now, apps);
        self.hear(now, sound);
        match &mut self.follows {
            Follows::Undecided => self.decide(now, apps, only_call),
            Follows::Everything { only } => {
                if let Some(playing) = only {
                    if audio_of(&playing.app, apps).is_some_and(|audio| audio.plays) {
                        playing.seen = now;
                    } else if now.duration_since(playing.seen) >= SETTLE {
                        *only = None;
                    }
                }
                self.join_expected();
            }
            Follows::App { .. } => {}
            Follows::Call(call) => {
                call.look(now, apps);
                if call.hears_elsewhere(&self.recorded) {
                    // Something taken for silent isn't, and which one is
                    // unknown.
                    for other in &mut self.others {
                        other.probed = Duration::ZERO;
                    }
                    for other in &mut call.bystanders {
                        other.silent = other.silent.map(|_| Duration::ZERO);
                    }
                }
                call.see_company(now, apps, &self.others);
            }
        }
        self.join_what_plays(now);
        self.take_turns(now, sound);
        self.sees_new_calls = true;
        self.looked = Some(now);
    }

    /// `now` on a clock that runs only while the apps can be read.
    fn seen_at(&self, now: Instant) -> Instant {
        match self.looked {
            Some(looked) if self.is_blind => looked,
            _ => now - self.blind_for,
        }
    }

    pub(super) fn listen(&self) -> Listen {
        Listen {
            hears: self
                .followed()
                .map_or(Hears::Everything, |app| Hears::App(app.id.clone())),
            probe: self.probing.as_ref().map(|(app, _)| app.clone()),
        }
    }

    /// The app that is heard alone. `None` while everything is.
    pub(super) fn followed(&self) -> Option<&App> {
        match &self.follows {
            Follows::App { app, .. } => Some(app),
            Follows::Call(call) => call.is_alone.then_some(&call.app),
            Follows::Undecided | Follows::Everything { .. } => None,
        }
    }

    /// The app whose call this follows, heard alone or not.
    pub(super) fn call(&self) -> Option<&App> {
        match &self.follows {
            Follows::Call(call) => Some(&call.app),
            Follows::Undecided | Follows::Everything { .. } | Follows::App { .. } => None,
        }
    }

    pub(super) fn is_blind(&self) -> bool {
        self.is_blind
    }

    pub(super) fn microphone(&self) -> Microphone {
        match &self.follows {
            Follows::Call(call) => call.microphone(self.looked),
            _ if let Some(awaited) = self.awaited()
                && !awaited.is_over =>
            {
                match (awaited.since, self.is_blind) {
                    (None, true) => Microphone::Closed,
                    (Some(_), false) if !awaited.call.lets_go.is_of_microphone() => {
                        Microphone::Open
                    }
                    _ => Microphone::Held,
                }
            }
            Follows::Undecided => {
                let mut microphone = Microphone::Closed;
                for other in self.others.iter().filter(|other| other.may_be_call()) {
                    if !other.is_surely_a_call() {
                        microphone = Microphone::Held;
                    } else if self.looked == Some(other.seen) {
                        return Microphone::Open;
                    }
                }
                microphone
            }
            Follows::Everything { .. } | Follows::App { .. } => Microphone::Closed,
        }
    }

    fn awaited(&self) -> Option<&Awaited> {
        self.alerted.as_ref().filter(|awaited| match &self.follows {
            Follows::Undecided | Follows::Everything { .. } => true,
            Follows::App { app, .. } => app.id == awaited.call.app.id,
            Follows::Call(_) => false,
        })
    }

    /// The call the person chose, until this follows it or gives it up.
    pub(super) fn chosen(&self) -> Option<&AlertedCall> {
        let awaited = self.awaited()?;
        let is_waited_for = self.looked.is_none_or(|now| awaited.is_waited_for(now));
        (is_waited_for && !awaited.is_over).then_some(&awaited.call)
    }

    pub(super) fn has_ended(&self, now: Instant) -> bool {
        let now = self.seen_at(now);
        matches!(&self.follows, Follows::Call(call)
            if call.lacking(now) == Some(Lack::Both)
                && !call.is_excused
                && (call.is_alone || call.is_by_itself(now)))
    }

    /// Whether its own sound showed that what this follows is a call. `true` also
    /// when it needed no proof.
    pub(super) fn is_proven(&self) -> bool {
        matches!(&self.follows, Follows::Call(call)
            if call.kept_since.is_none() || call.is_heard)
    }

    pub(super) fn may_be_over(&self, now: Instant) -> bool {
        let now = self.seen_at(now);
        matches!(&self.follows, Follows::Call(call)
            if call.lacking(now).is_some_and(|lack| !call.accepted.contains(&lack)))
    }

    pub(super) fn another(&self, now: Instant) -> Option<Another<'_>> {
        let seen_at = self.seen_at(now);
        let other = self.other_call()?;
        let can_keep = match &self.follows {
            Follows::Undecided => return None,
            Follows::Everything { only } => only.is_some(),
            Follows::App { .. } => true,
            Follows::Call(call) => !self.has_ended(now) && call.can_be_heard_alone(seen_at),
        };
        Some(Another {
            app: &self.others[other].app,
            can_keep,
        })
    }

    /// The person said that the call isn't over.
    pub(super) fn go_on(&mut self, now: Instant) {
        let now = self.seen_at(now);
        if let Follows::Call(call) = &mut self.follows
            && let Some(lack) = call.lacking(now)
        {
            call.accepted.push(lack);
            call.is_excused = true;
        }
    }

    /// The person chose what this follows over [`Self::another`].
    pub(super) fn keep(&mut self) {
        let Some(other) = self.other_call() else {
            return;
        };
        let other = &mut self.others[other];
        let (app, awaits_call) = match &mut self.follows {
            Follows::Everything { only: Some(only) } => (&only.app, false),
            Follows::App { app, awaits_call } => (&*app, *awaits_call),
            Follows::Call(call) => {
                call.is_alone = true;
                call.bystanders.clear();
                other.is_ignored = true;
                return;
            }
            Follows::Undecided | Follows::Everything { only: None } => {
                other.is_ignored = true;
                return;
            }
        };
        if app.id == other.app.id {
            let app = app.clone();
            self.follow_call(app, true);
        } else {
            other.is_ignored = true;
            self.follows = Follows::App {
                app: app.clone(),
                awaits_call,
            };
        }
    }

    /// An index into `others`. A call that was on while the session settled on
    /// everything is part of that, so nobody is asked about it.
    fn other_call(&self) -> Option<usize> {
        let hears_everything = matches!(self.follows, Follows::Everything { .. });
        self.others
            .iter()
            .position(|other| other.is_call() && !(hears_everything && other.is_expected))
    }

    fn candidate(&self, app: &App, now: Instant) -> Option<&Other> {
        self.others
            .iter()
            .find(|other| other.app.id == app.id && (other.seen == now || other.is_lasting()))
    }

    fn see_others(&mut self, now: Instant, apps: &[AppAudio]) {
        let followed = match &self.follows {
            Follows::Call(call) => Some(call.app.id.as_str()),
            Follows::Undecided | Follows::Everything { .. } | Follows::App { .. } => None,
        };
        for audio in apps.iter().filter(|audio| audio.plays && audio.records) {
            if followed == Some(audio.app.id.as_str()) {
                continue;
            }
            match self
                .others
                .iter_mut()
                .find(|other| other.app.id == audio.app.id)
            {
                Some(other) => other.seen = now,
                None => self.others.push(Other {
                    app: audio.app.clone(),
                    since: now,
                    seen: now,
                    sound: Run::default(),
                    is_heard: false,
                    given: Duration::ZERO,
                    probed: Duration::ZERO,
                    is_expected: matches!(self.follows, Follows::Undecided),
                    is_ignored: !self.sees_new_calls,
                }),
            }
        }
        self.others
            .retain(|other| now.duration_since(other.seen) < SETTLE);
    }

    fn hear(&mut self, now: Instant, sound: &Sound) {
        let more = self.recorded.hear(now, sound.recorded);
        if let Follows::Call(call) = &mut self.follows {
            if call.is_alone {
                // Nothing probes it then.
                call.sound.add(now, more);
                call.is_heard |= call.sound.is_proof();
            }
            let is_measured = matches!(&sound.probed, Some((app, _)) if *app == call.app.id);
            call.measured_since = call.measured_since.or(Some(now)).filter(|_| is_measured);
        }
        let since_last = self
            .looked
            .map_or(Duration::ZERO, |looked| now.duration_since(looked));
        let Some((app, _)) = &self.probing else {
            return;
        };
        let heard = sound
            .probed
            .as_ref()
            .filter(|(probed, _)| probed == app)
            .map(|(_, heard)| *heard);
        if let Follows::Call(call) = &mut self.follows {
            if call.app.id == *app {
                if let Some(heard) = heard {
                    call.sound.hear(now, heard);
                    call.is_heard |= call.sound.is_proof();
                }
                return;
            }
            if let Some(bystander) = call.bystanders.iter_mut().find(|other| other.app == *app) {
                bystander.given += since_last;
                if let Some(heard) = heard {
                    bystander.silent = bystander
                        .silent
                        .filter(|_| heard < ELSEWHERE)
                        .map(|silent| silent + since_last);
                }
                return;
            }
        }
        let Some(other) = self.others.iter_mut().find(|other| other.app.id == *app) else {
            return;
        };
        other.given += since_last;
        if let Some(heard) = heard {
            other.probed += since_last;
            other.sound.hear(now, heard);
            other.is_heard |= other.is_lasting() && other.sound.is_proof();
        }
    }

    fn decide(&mut self, now: Instant, apps: &[AppAudio], only_call: Option<&AlertedCall>) {
        if let Some(awaited) = self.alerted.as_ref().filter(|it| it.is_waited_for(now)) {
            // While the alerted call only pauses, it is still the one the
            // person means.
            let app = &awaited.call.app;
            let mut others = self.others.iter();
            if others.any(|other| other.app.id == app.id && other.is_lasting()) {
                let app = app.clone();
                self.follow_call(app, false);
            }
            return;
        }
        let heard = self.others.iter().filter(|other| other.is_heard);
        if let Some(call) = heard.min_by_key(|other| other.since) {
            // A second call leads to a question, because nothing tells which
            // one the person means.
            let is_clear = self
                .others
                .iter()
                .all(|other| other.is_heard || other.had_its_turn());
            if is_clear {
                let app = call.app.clone();
                self.follow_call(app, false);
            }
            return;
        }
        // It may stay silent for as long as the person presents.
        if let Some(call) = self
            .others
            .iter()
            .find(|other| other.seen == now && other.is_surely_a_call())
        {
            if call.is_lasting() {
                let app = call.app.clone();
                self.follow_call(app, false);
            }
            return;
        }
        let only = only_call
            .filter(|_| self.alerted.is_none())
            .and_then(|call| self.candidate(&call.app, now));
        if let Some(call) = only
            && !self.may_be_something_else(now, call, apps)
        {
            let (app, since) = (call.app.clone(), call.since);
            self.follow_call(app, false);
            if let Follows::Call(call) = &mut self.follows {
                call.kept_since = Some(since);
            }
            return;
        }
        let enough = if self.others.is_empty() {
            NO_CALL
        } else {
            NO_CALL_BESIDE
        };
        if self.recorded.lasted >= enough && self.others.iter().all(Other::had_its_turn) {
            let mut playing = apps.iter().filter(|audio| {
                audio.plays && !self.others.iter().any(|other| other.app.id == audio.app.id)
            });
            let only = playing.next().filter(|_| playing.next().is_none());
            self.follows = Follows::Everything {
                only: only.map(|audio| Playing {
                    app: audio.app.clone(),
                    seen: now,
                }),
            };
        }
    }

    /// Whether the session may be about what plays beside `call`, as a video does
    /// beside a noise filter that holds its streams open. It gets a moment to be
    /// heard.
    fn may_be_something_else(&self, now: Instant, call: &Other, apps: &[AppAudio]) -> bool {
        let plays = |audio: &AppAudio| audio.plays && !audio.records && audio.app.id != call.app.id;
        if !apps.iter().any(plays) {
            return false;
        }
        let own = call.sound.rose.unwrap_or(call.since);
        let is_heard = self
            .recorded
            .rose
            .is_some_and(|rose| rose.saturating_duration_since(own) >= ELSEWHERE);
        // A notice sounds for less than that, and leaves the call silent again.
        let goes_on = self.recorded.is_on(now) && self.recorded.lasted >= ELSEWHERE;
        !call.is_lasting() || is_heard && goes_on
    }

    /// Gives each app that may be in a call its turn, so one that only holds
    /// its streams open never keeps another from being heard.
    fn take_turns(&mut self, now: Instant, sound: &Sound) {
        let mut beside = None;
        if let Follows::Call(call) = &self.follows {
            if !call.is_alone && call.quiet_since.is_some() {
                if !matches!(&self.probing, Some((probed, _)) if *probed == call.app.id) {
                    self.probing = Some((call.app.id.clone(), now));
                }
                return;
            }
            if call.is_alone
                || !self
                    .others
                    .iter()
                    .any(|other| other.waits() && !other.is_silent())
            {
                beside = Some(call);
            }
        }
        let is_undecided = matches!(self.follows, Follows::Undecided);
        let calls = self
            .others
            .iter()
            .filter(|other| other.may_be_call() && (is_undecided || other.is_lasting()))
            .map(|other| Turn {
                app: &other.app.id,
                given: other.given,
                since: other.since,
                keeps_probe: other.sound.is_on(now),
            });
        let bystanders = beside
            .into_iter()
            .flat_map(|call| call.bystander_turns(sound));
        let mut waiting = calls.chain(bystanders);
        let priority = |turn: &Turn<'_>| (turn.given, now.duration_since(turn.since));
        let next = waiting
            .clone()
            .filter(|turn| !matches!(&self.probing, Some((app, _)) if turn.app == app))
            .min_by_key(priority);
        if let Some((app, since)) = &self.probing
            && let Some(current) = waiting.find(|turn| turn.app == app)
        {
            let Some(next) = &next else {
                return;
            };
            if current.keeps_probe
                || now.duration_since(*since) < next.given.clamp(TURN, LONGEST_TURN)
                || is_undecided && priority(&current) < priority(next)
            {
                return;
            }
        }
        self.probing = next.map(|turn| (turn.app.to_owned(), now));
    }

    fn join_what_plays(&mut self, now: Instant) {
        let is_alone = matches!(self.follows, Follows::App { .. });
        let app = match &self.follows {
            _ if let Some(awaited) = self.awaited()
                && !awaited.is_waited_for(now) =>
            {
                &awaited.call.app
            }
            Follows::App { app, awaits_call }
                if *awaits_call || CALLS_ONLY.contains(&app.id.as_str()) =>
            {
                app
            }
            Follows::Everything {
                only: Some(Playing { app, .. }),
            } if CALLS_ONLY.contains(&app.id.as_str()) => app,
            Follows::Undecided
            | Follows::Everything { .. }
            | Follows::App { .. }
            | Follows::Call(_) => return,
        };
        if self.candidate(app, now).is_some() {
            self.follow_call(app.clone(), is_alone);
        }
    }

    /// Follows a call that was silent while something else played.
    fn join_expected(&mut self) {
        let call = self
            .others
            .iter()
            .find(|other| other.is_expected && other.is_call());
        if let Some(app) = call.map(|other| other.app.clone()) {
            self.follow_call(app, false);
        }
    }

    fn follow_call(&mut self, app: App, is_alone: bool) {
        self.alerted = None;
        let other = self.others.iter().position(|other| other.app.id == app.id);
        let sound = other.map_or_else(Run::default, |other| self.others.swap_remove(other).sound);
        self.follows = Follows::Call(Call {
            app,
            kept_since: None,
            is_heard: false,
            is_alone,
            sound,
            measured_since: None,
            bystanders: Vec::new(),
            quiet_since: None,
            lacks: None,
            accepted: Vec::new(),
            is_excused: false,
        });
    }
}

impl Call {
    fn look(&mut self, now: Instant, apps: &[AppAudio]) {
        let (plays, records) =
            audio_of(&self.app, apps).map_or((false, false), |audio| (audio.plays, audio.records));
        let lack = match (plays, records) {
            (true, true) => None,
            (true, false) => Some(Lack::Microphone),
            (false, true) => Some(Lack::Sound),
            (false, false) => Some(Lack::Both),
        };
        self.is_excused &= lack.is_some();
        if lack != Some(Lack::Both) {
            // It came back, so the next time may be a hang-up.
            self.accepted.retain(|lack| *lack != Lack::Both);
        }
        self.lacks = lack.map(|lack| match self.lacks {
            Some((before, since)) if before == lack => (lack, since),
            _ => (lack, now),
        });
    }

    /// What was said while its app stopped both is kept only if the call goes
    /// on, or the person says that it does.
    fn microphone(&self, now: Option<Instant>) -> Microphone {
        let goes_on = self.accepted.contains(&Lack::Both);
        if goes_on || self.lacks.is_none_or(|(lack, _)| lack != Lack::Both) {
            return match now.zip(self.kept_since) {
                Some((now, since)) => Microphone::OpenSince(now.duration_since(since)),
                None => Microphone::Open,
            };
        }
        match now.and_then(|now| self.lacking(now)) {
            Some(_) => Microphone::Closed,
            None => Microphone::Held,
        }
    }

    /// What plays beside the call may be what the session is about, so hearing
    /// the call alone must lose none of it.
    fn can_be_heard_alone(&self, now: Instant) -> bool {
        self.is_alone || self.is_by_itself(now) || self.bystanders.iter().all(Bystander::is_idle)
    }

    fn hears_elsewhere(&self, recorded: &Run) -> bool {
        !self.is_alone && recorded.has_more_than(&self.sound, self.measured_since)
    }

    fn see_company(&mut self, now: Instant, apps: &[AppAudio], others: &[Other]) {
        if self.is_alone {
            // An app that was silent as this narrowed to the call may begin to
            // sound only now, as a webinar does. What starts to play later is
            // something else.
            self.bystanders.retain(|other| {
                apps.iter()
                    .any(|audio| audio.plays && audio.app.id == other.app)
            });
            self.is_alone = self.bystanders.iter().all(|other| other.silent.is_some());
            return;
        }
        let mut has_company = false;
        for audio in apps
            .iter()
            .filter(|audio| audio.plays && audio.app.id != self.app.id)
        {
            let app = &audio.app.id;
            if let Some(other) = others.iter().find(|other| other.app.id == *app) {
                has_company |= !other.is_silent();
                continue;
            }
            match self.bystanders.iter_mut().find(|other| other.app == *app) {
                Some(bystander) => {
                    bystander.seen = now;
                    has_company |= !bystander.is_idle();
                }
                None => {
                    has_company = true;
                    self.bystanders.push(Bystander {
                        app: app.clone(),
                        since: now,
                        seen: now,
                        given: Duration::ZERO,
                        silent: Some(Duration::ZERO),
                    });
                }
            }
        }
        self.bystanders
            .retain(|other| now.duration_since(other.seen) < SETTLE);
        self.quiet_since = self.quiet_since.or(Some(now)).filter(|_| !has_company);
        self.is_alone = self.is_by_itself(now) && self.sound.is_on(now);
    }

    fn bystander_turns<'a>(&'a self, sound: &'a Sound) -> impl Iterator<Item = Turn<'a>> + Clone {
        self.bystanders
            .iter()
            .filter(move |other| self.is_alone || other.silent.is_some() && !other.is_idle())
            .map(move |other| Turn {
                app: &other.app,
                given: other.given,
                since: other.since,
                // Finish measuring a mixed stream until it sounds or proves idle.
                // An unopened tap earns no such priority.
                keeps_probe: !self.is_alone
                    && matches!(&sound.probed, Some((app, _)) if *app == other.app),
            })
    }

    fn is_by_itself(&self, now: Instant) -> bool {
        self.quiet_since
            .is_some_and(|since| now.duration_since(since) >= SETTLE)
    }

    fn lacking(&self, now: Instant) -> Option<Lack> {
        self.lacks
            .filter(|(_, since)| now.duration_since(*since) >= SETTLE)
            .map(|(lack, _)| lack)
    }
}

impl Bystander {
    fn is_idle(&self) -> bool {
        self.silent.is_some_and(|silent| silent >= IDLE)
    }
}

impl Other {
    fn is_lasting(&self) -> bool {
        self.seen.duration_since(self.since) >= ANOTHER_CALL
    }

    fn is_call(&self) -> bool {
        self.is_heard && !self.is_ignored
    }

    fn may_be_call(&self) -> bool {
        !self.is_heard && !self.is_ignored
    }

    fn is_surely_a_call(&self) -> bool {
        !self.is_ignored && CALLS_ONLY.contains(&self.app.id.as_str())
    }

    fn waits(&self) -> bool {
        self.may_be_call() && self.is_lasting()
    }

    fn is_silent(&self) -> bool {
        !self.is_heard && self.probed >= TURN
    }

    /// A tap that never opens measures nothing, so a long time with the probe
    /// counts too.
    fn had_its_turn(&self) -> bool {
        self.probed >= TURN || self.given >= 3 * TURN
    }
}

impl Run {
    /// Returns how much more it sounded than at the last look.
    fn hear(&mut self, now: Instant, total: Duration) -> Duration {
        // A probe that begins again counts from zero.
        let more = total.checked_sub(self.total).unwrap_or(total);
        self.total = total;
        self.add(now, more);
        more
    }

    fn add(&mut self, now: Instant, more: Duration) {
        if more.is_zero() {
            return;
        }
        if self.is_on(now) {
            self.lasted += more;
        } else {
            self.in_turns = self.turns();
            self.lasted = more;
        }
        self.rose = Some(now);
    }

    fn turns(&self) -> Duration {
        let is_turn = self.lasted >= SPOKEN_TURN;
        self.in_turns + if is_turn { self.lasted } else { Duration::ZERO }
    }

    fn is_proof(&self) -> bool {
        self.lasted >= PROOF || self.turns() >= PROOF_IN_TURNS
    }

    /// `measured` is since when `own` is measured. A sound from before then
    /// proves nothing.
    fn has_more_than(&self, own: &Self, measured: Option<Instant>) -> bool {
        let (Some(rose), Some(measured)) = (self.rose, measured) else {
            return false;
        };
        let own = own.rose.map_or(measured, |own| own.max(measured));
        rose.saturating_duration_since(own) >= ELSEWHERE
    }

    fn is_on(&self, now: Instant) -> bool {
        self.rose
            .is_some_and(|rose| now.duration_since(rose) < RUN_BREAK)
    }
}

fn audio_of<'a>(app: &App, apps: &'a [AppAudio]) -> Option<&'a AppAudio> {
    apps.iter().find(|audio| audio.app.id == app.id)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::alerts::LetsGo;
    use super::*;

    pub(in super::super) fn app(id: &str) -> App {
        App {
            id: id.to_owned(),
            name: id.to_owned(),
        }
    }

    pub(in super::super) fn audio(id: &str, plays: bool, records: bool) -> AppAudio {
        AppAudio {
            app: app(id),
            plays,
            records,
        }
    }

    pub(in super::super) const LOOK: Duration = Duration::from_millis(200);

    pub(in super::super) fn hear(sound: &mut Sound, listen: Option<&Listen>, sounding: &[&str]) {
        let Some(listen) = listen else {
            sound.probed = None;
            return;
        };
        let is_heard = match &listen.hears {
            Hears::Everything => !sounding.is_empty(),
            Hears::App(app) => sounding.contains(&app.as_str()),
        };
        if is_heard {
            sound.recorded += LOOK;
        }
        let Some(probe) = &listen.probe else {
            sound.probed = None;
            return;
        };
        let before = sound.of(probe);
        let more = if sounding.contains(&probe.as_str()) {
            LOOK
        } else {
            Duration::ZERO
        };
        sound.probed = Some((probe.clone(), before + more));
    }

    const ZOOM: &str = "us.zoom.xos";
    const FACETIME: &str = "com.apple.FaceTime";
    const PODCASTS: &str = "com.apple.podcasts";
    const BRAVE: &str = "com.brave.Browser";

    struct Shown {
        tracker: CallTracker,
        now: Instant,
        sound: Sound,
    }

    impl Shown {
        fn new() -> Self {
            Self::with(CallTracker::new())
        }

        fn with(tracker: CallTracker) -> Self {
            Self {
                tracker,
                now: Instant::now(),
                sound: Sound::default(),
            }
        }

        fn on_zoom() -> Self {
            let mut shown = Self::new();
            shown.for_seconds(30.0, &[in_call(ZOOM)], &[ZOOM]);
            assert_eq!(shown.followed(), Some(ZOOM));
            shown
        }

        fn for_seconds(&mut self, seconds: f64, apps: &[AppAudio], sounding: &[&str]) -> &mut Self {
            self.for_seconds_unless_broken(seconds, apps, sounding, "")
        }

        /// The probe's tap on `broken` never opens.
        fn for_seconds_unless_broken(
            &mut self,
            seconds: f64,
            apps: &[AppAudio],
            sounding: &[&str],
            broken: &str,
        ) -> &mut Self {
            let until = self.now + Duration::from_secs_f64(seconds);
            while self.now < until {
                self.tracker.look(self.now, Some(apps), &self.sound, None);
                let mut listen = self.tracker.listen();
                listen.probe = listen.probe.filter(|app| app != broken);
                hear(&mut self.sound, Some(&listen), sounding);
                self.now += LOOK;
            }
            self.tracker.look(self.now, Some(apps), &self.sound, None);
            self
        }

        fn followed(&self) -> Option<&str> {
            self.tracker.followed().map(|app| app.id.as_str())
        }

        fn call(&self) -> Option<&str> {
            self.tracker.call().map(|app| app.id.as_str())
        }

        fn microphone(&self) -> Microphone {
            self.tracker.microphone()
        }

        fn another(&self) -> Option<(&str, bool)> {
            self.tracker
                .another(self.now)
                .map(|another| (another.app.id.as_str(), another.can_keep))
        }

        fn may_be_over(&self) -> bool {
            self.tracker.may_be_over(self.now)
        }

        fn has_ended(&self) -> bool {
            self.tracker.has_ended(self.now)
        }
    }

    fn in_call(id: &str) -> AppAudio {
        audio(id, true, true)
    }

    #[test]
    fn a_call_is_followed_alone_only_once_its_own_sound_is_heard() {
        let mut shown = Shown::new();
        shown.for_seconds(60.0, &[], &[]);
        shown.for_seconds(60.0, &[in_call(BRAVE)], &[]);
        assert_eq!(shown.followed(), None);
        assert_eq!(shown.tracker.listen().hears, Hears::Everything);

        shown.for_seconds(4.0, &[in_call(BRAVE)], &[BRAVE]);
        assert_eq!(shown.call(), None, "a notice can be that long");
        shown.for_seconds(2.0, &[in_call(BRAVE)], &[BRAVE]);
        assert_eq!((shown.call(), shown.followed()), (Some(BRAVE), None));
        shown.for_seconds(4.0, &[in_call(BRAVE)], &[BRAVE]);
        assert_eq!(shown.followed(), Some(BRAVE));

        let mut shown = Shown::new();
        shown.for_seconds(60.0, &[in_call(ZOOM)], &[]);
        assert_eq!(shown.call(), Some(ZOOM), "it needs no proof");
        assert_eq!(shown.followed(), None, "but may not be all there is");
    }

    const HOLDER: &str = "test.audio-filter";

    #[test]
    fn chimes_add_up_to_nothing() {
        let waiting = [in_call(BRAVE)];
        let mut shown = Shown::new();
        for _ in 0..20 {
            shown
                .for_seconds(2.0, &waiting, &[BRAVE])
                .for_seconds(30.0, &waiting, &[]);
        }
        assert_eq!(shown.call(), None, "chimes are no call");

        let mut shown = Shown::new();
        for _ in 0..20 {
            shown
                .for_seconds(2.0, &[audio(PODCASTS, true, false)], &[PODCASTS])
                .for_seconds(30.0, &[], &[]);
        }
        shown.for_seconds(12.0, &[in_call(BRAVE)], &[BRAVE]);
        assert_eq!(shown.followed(), Some(BRAVE), "nor do they rule one out");
    }

    #[test]
    fn a_silent_stream_left_open_neither_hides_a_call_nor_ends_with_it() {
        let idle = audio("com.apple.CoreSimulator", true, false);
        let mut shown = Shown::new();
        shown
            .for_seconds(120.0, std::slice::from_ref(&idle), &[])
            .for_seconds(20.0, &[idle.clone(), in_call(ZOOM)], &[ZOOM]);
        assert_eq!((shown.call(), shown.followed()), (Some(ZOOM), None));

        shown.for_seconds(30.0, &[idle.clone(), in_call(ZOOM)], &[ZOOM]);
        assert_eq!(shown.followed(), Some(ZOOM), "the other one is only idle");
        shown.for_seconds(5.0, &[idle], &[]);
        assert!(shown.has_ended());
    }

    #[test]
    fn the_microphone_is_kept_only_once_it_is_a_call() {
        let music = audio(PODCASTS, true, false);
        let both = [in_call(HOLDER), music.clone()];
        let mut shown = Shown::new();
        shown.for_seconds(30.0, &[music], &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Closed, "only music");

        let mut shown = Shown::new();
        shown.for_seconds(3.0, &both, &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Held);
        shown.for_seconds(40.0, &both, &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Closed);

        let mut shown = Shown::new();
        shown.for_seconds(3.0, &[in_call(ZOOM)], &[ZOOM]);
        assert_eq!(shown.microphone(), Microphone::Open, "only it is heard");
        shown.for_seconds(4.0, &[in_call(ZOOM)], &[ZOOM]);
        assert_eq!(shown.call(), Some(ZOOM));
        shown.for_seconds(2.0, &[], &[]);
        assert_eq!(shown.microphone(), Microphone::Held, "it may come back");
        shown.for_seconds(1.0, &[in_call(ZOOM)], &[ZOOM]);
        assert_eq!(shown.microphone(), Microphone::Open);
    }

    #[test]
    fn someone_who_presents_to_a_silent_call_is_kept() {
        let mut shown = Shown::new();
        shown
            .for_seconds(60.0, &[in_call(ZOOM)], &[])
            .for_seconds(0.4, &[in_call(ZOOM)], &[ZOOM])
            .for_seconds(5.0, &[in_call(ZOOM)], &[]);
        assert_eq!(shown.microphone(), Microphone::Open);

        let video = [in_call(ZOOM), audio(BRAVE, true, false)];
        let mut shown = Shown::new();
        shown
            .for_seconds(20.0, &[in_call(ZOOM)], &[])
            .for_seconds(60.0, &video, &[BRAVE]);
        assert_eq!(shown.microphone(), Microphone::Open, "shares a video");
        let teams = "com.microsoft.teams2";
        let video = [in_call(ZOOM), audio(BRAVE, true, false), in_call(teams)];
        shown.for_seconds(9.0, &video, &[BRAVE, teams]);
        assert_eq!(shown.another().map(|(app, _)| app), Some(teams));
    }

    #[test]
    fn a_page_that_may_only_hold_the_microphone_opens_it_once_it_is_a_call() {
        let page = [in_call(BRAVE)];
        let mut shown = Shown::new();
        shown
            .for_seconds(30.0, &page, &[])
            .for_seconds(2.0, &page, &[BRAVE])
            .for_seconds(30.0, &page, &[]);
        assert_eq!(shown.microphone(), Microphone::Held, "a chime is no proof");

        while shown.call().is_none() {
            assert_eq!(shown.microphone(), Microphone::Held, "or its words go");
            shown.for_seconds(0.2, &page, &[BRAVE]);
        }
        assert_eq!(shown.microphone(), Microphone::Open);
    }

    #[test]
    fn a_silent_filter_gives_a_late_call_time_to_be_heard() {
        let both = [in_call(HOLDER), in_call(BRAVE)];
        let mut shown = Shown::new();
        shown
            .for_seconds(90.0, &both[..1], &[])
            .for_seconds(31.0, &both, &[]);
        assert_eq!(shown.microphone(), Microphone::Held);

        shown.for_seconds(5.0, &both, &[BRAVE]);
        assert_eq!(shown.call(), Some(BRAVE));
        assert_eq!(shown.microphone(), Microphone::Open);
    }

    #[test]
    fn a_filter_that_only_holds_the_microphone_never_opens_it() {
        let music = audio(PODCASTS, true, false);
        let mut shown = Shown::new();
        shown.for_seconds(60.0, &[in_call(HOLDER)], &[]);
        assert_eq!(shown.microphone(), Microphone::Held);
        for _ in 0..40 {
            shown.for_seconds(1.0, &[in_call(HOLDER), music.clone()], &[PODCASTS]);
            assert_ne!(shown.microphone(), Microphone::Open);
        }
        assert_eq!(shown.microphone(), Microphone::Closed);

        let mut shown = Shown::new();
        shown
            .for_seconds(0.4, &[in_call(BRAVE), music.clone()], &[PODCASTS])
            .for_seconds(5.0, &[in_call(BRAVE), music], &[])
            .for_seconds(6.0, &[in_call(BRAVE)], &[BRAVE]);
        assert_eq!(shown.microphone(), Microphone::Open, "a chime is nothing");
    }

    #[test]
    fn what_is_said_after_a_hang_up_is_not_kept_while_music_plays() {
        let music = audio(PODCASTS, true, false);
        let mut shown = Shown::new();
        shown
            .for_seconds(20.0, &[in_call(ZOOM), music.clone()], &[ZOOM, PODCASTS])
            .for_seconds(3.0, std::slice::from_ref(&music), &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Held);
        shown.for_seconds(2.0, std::slice::from_ref(&music), &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Closed);

        let now = shown.now;
        shown.tracker.go_on(now);
        shown.for_seconds(1.0, std::slice::from_ref(&music), &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Open, "the person said so");
        shown
            .for_seconds(5.0, &[in_call(ZOOM), music.clone()], &[ZOOM])
            .for_seconds(2.0, &[music], &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Held, "not for good");
    }

    #[test]
    fn not_over_while_muted_says_nothing_about_a_hang_up() {
        let music = audio(PODCASTS, true, false);
        let muted = audio(ZOOM, true, false);
        let call = [in_call(ZOOM), music.clone()];
        let mut shown = Shown::new();
        shown
            .for_seconds(20.0, &call, &[ZOOM, PODCASTS])
            .for_seconds(6.0, std::slice::from_ref(&music), &[PODCASTS]);
        assert!(shown.may_be_over());
        let now = shown.now;
        shown.tracker.go_on(now);
        shown
            .for_seconds(20.0, &call, &[ZOOM, PODCASTS])
            .for_seconds(6.0, &[muted, music.clone()], &[ZOOM, PODCASTS]);
        assert!(shown.may_be_over());
        let now = shown.now;
        shown.tracker.go_on(now);
        shown.for_seconds(6.0, &[music], &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Closed);
        assert!(shown.may_be_over());
    }

    #[test]
    fn a_conversation_in_short_turns_is_a_call() {
        let mut shown = Shown::new();
        for _ in 0..2 {
            shown
                .for_seconds(4.4, &[in_call(BRAVE)], &[BRAVE])
                .for_seconds(6.0, &[in_call(BRAVE)], &[]);
        }
        assert_eq!(shown.call(), Some(BRAVE));
    }

    #[test]
    fn what_was_silent_counts_again_once_it_sounds() {
        let idle = "com.hnc.Discord";
        for late in [audio(BRAVE, true, false), in_call("com.microsoft.teams2")] {
            let late_id = late.app.id.clone();
            let apps = [in_call(idle), late.clone()];
            let mut shown = Shown::new();
            shown
                .for_seconds(8.0, &[in_call(idle)], &[idle])
                .for_seconds(50.0, &apps, &[])
                .for_seconds(600.0, &apps, &[&late_id])
                .for_seconds(0.4, &apps, &[idle])
                .for_seconds(600.0, &apps, &[&late_id]);
            assert_eq!(shown.followed(), None, "{late_id}");

            shown.for_seconds(10.0, &[late], &[&late_id]);
            assert!(!shown.has_ended(), "{late_id}");
        }
    }

    #[test]
    fn a_webinar_that_begins_after_aria_narrowed_to_a_call_is_heard() {
        let idle = "com.hnc.Discord";
        let apps = [in_call(idle), audio(BRAVE, true, false)];
        let mut shown = Shown::new();
        shown
            .for_seconds(8.0, &apps, &[idle])
            .for_seconds(40.0, &apps, &[])
            .for_seconds(0.4, &apps, &[idle])
            .for_seconds(1.0, &apps, &[]);
        assert_eq!(shown.followed(), Some(idle));

        shown.for_seconds(6.0, &apps, &[BRAVE]);
        assert_eq!(shown.followed(), None);
        shown.for_seconds(600.0, &apps, &[BRAVE]);
        assert_eq!(shown.followed(), None);
        shown.for_seconds(10.0, &apps[1..], &[BRAVE]);
        assert!(!shown.has_ended());
    }

    #[test]
    fn what_starts_beside_a_call_heard_alone_is_not_recorded() {
        let mut shown = Shown::on_zoom();
        let apps = [in_call(ZOOM), audio(BRAVE, true, false)];
        shown.for_seconds(60.0, &apps, &[ZOOM, BRAVE]);
        assert_eq!(shown.followed(), Some(ZOOM));
    }

    #[test]
    fn only_what_can_be_heard_apart_can_be_kept() {
        let idle = "com.hnc.Discord";
        let mut apps = vec![in_call(idle), audio(BRAVE, true, false)];
        let mut shown = Shown::new();
        shown
            .for_seconds(12.0, &apps, &[BRAVE, idle])
            .for_seconds(60.0, &apps, &[BRAVE]);
        apps.push(in_call(FACETIME));
        shown.for_seconds(20.0, &apps, &[BRAVE, FACETIME]);
        assert_eq!(shown.another(), Some((FACETIME, false)));
    }

    #[test]
    fn a_call_is_heard_alone_beside_any_mix_of_idle_apps() {
        let idle = [
            in_call(HOLDER),
            audio("com.apple.CoreSimulator", true, false),
            audio("test.game", true, false),
            in_call(ZOOM),
        ];
        let mut shown = Shown::new();
        shown.for_seconds(90.0, &idle, &[ZOOM]);
        assert_eq!(shown.followed(), Some(ZOOM));

        shown.for_seconds(5.0, &idle[..3], &[]);
        assert!(shown.has_ended());
    }

    #[test]
    fn a_call_that_ends_beside_something_that_sounds_only_asks() {
        let video = audio(BRAVE, true, false);
        let mut shown = Shown::new();
        shown
            .for_seconds(60.0, &[in_call(ZOOM), video.clone()], &[ZOOM, BRAVE])
            .for_seconds(5.0, &[video], &[]);
        assert!(!shown.has_ended(), "the video may be what counts");
        assert!(shown.may_be_over());
    }

    #[test]
    fn a_call_beside_music_is_heard_alone_once_the_music_stops() {
        let music = audio(PODCASTS, true, false);
        let mut shown = Shown::new();
        shown.for_seconds(30.0, &[in_call(ZOOM), music], &[ZOOM, PODCASTS]);
        assert_eq!((shown.call(), shown.followed()), (Some(ZOOM), None));

        shown.for_seconds(20.0, &[in_call(ZOOM)], &[]);
        assert_eq!(shown.followed(), None, "it makes no sound of its own");
        shown.for_seconds(1.0, &[in_call(ZOOM)], &[ZOOM]);
        assert_eq!(shown.followed(), Some(ZOOM));

        shown.for_seconds(5.0, &[], &[]);
        assert!(shown.has_ended());
    }

    #[test]
    fn two_calls_heard_at_the_start_ask_which_one() {
        let mut shown = Shown::new();
        let both = [in_call(ZOOM), in_call(FACETIME)];
        shown.for_seconds(30.0, &both, &[ZOOM, FACETIME]);
        assert_eq!(shown.another(), Some((FACETIME, true)));

        shown.tracker.keep();
        shown.for_seconds(10.0, &both, &[ZOOM, FACETIME]);
        assert_eq!(shown.another(), None);
        assert_eq!(shown.followed(), Some(ZOOM));
    }

    fn alerted(id: &str) -> Shown {
        Shown::with(CallTracker::alerted(AlertedCall {
            app: app(id),
            site: None,
            lets_go: LetsGo::default(),
        }))
    }

    #[test]
    fn the_call_the_person_said_it_is_needs_no_proof() {
        let mut shown = alerted(BRAVE);
        shown.for_seconds(0.0, &[in_call(BRAVE)], &[]);
        assert_eq!(shown.microphone(), Microphone::Open, "at once");
        assert_eq!(shown.call(), None);
        shown.for_seconds(3.0, &[in_call(BRAVE)], &[]);
        assert_eq!(shown.call(), Some(BRAVE));
        shown.for_seconds(30.0, &[in_call(BRAVE)], &[]);
        assert_eq!(shown.tracker.listen().hears, Hears::Everything);
        shown.for_seconds(2.0, &[in_call(BRAVE)], &[BRAVE]);
        assert_eq!(shown.followed(), Some(BRAVE));

        let mut shown = alerted(BRAVE);
        shown.for_seconds(60.0, &[in_call(HOLDER)], &[]);
        assert_eq!(shown.call(), None, "that says nothing about another app");
    }

    #[test]
    fn a_second_call_beside_the_alerted_one_asks_which_one() {
        for (meant, other) in [(BRAVE, FACETIME), (ZOOM, FACETIME), (FACETIME, ZOOM)] {
            let mut shown = alerted(meant);
            let both = [in_call(FACETIME), in_call(meant), in_call(other)];
            shown.for_seconds(30.0, &both, &[meant, other]);
            assert_eq!(shown.call(), Some(meant));
            assert_eq!(shown.another(), Some((other, true)));
        }
    }

    #[test]
    fn an_alerted_call_that_pauses_as_the_session_starts_is_still_the_one() {
        let video = [audio(PODCASTS, true, false)];
        let muted = [
            in_call(FACETIME),
            audio(BRAVE, true, false),
            audio(PODCASTS, true, false),
        ];
        let mut shown = alerted(BRAVE);
        shown.for_seconds(50.0, &muted, &[FACETIME, BRAVE, PODCASTS]);
        assert_eq!(shown.call(), None, "it may go on");
        assert_eq!(shown.microphone(), Microphone::Held);
        shown.for_seconds(3.0, &[in_call(BRAVE), in_call(FACETIME)], &[BRAVE]);
        assert_eq!(shown.call(), Some(BRAVE));

        let mut shown = alerted(BRAVE);
        shown.for_seconds(2.0, &video, &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Held, "it may come back");
        shown.for_seconds(10.0, &video, &[PODCASTS]);
        assert_eq!(shown.microphone(), Microphone::Closed);
        let [video] = video;
        shown.for_seconds(0.0, &[video, in_call(BRAVE)], &[PODCASTS]);
        assert_eq!(shown.call(), Some(BRAVE), "the person said so");
    }

    #[test]
    fn an_alerted_call_opens_the_microphone_only_while_it_is_seen_to_use_one() {
        let mut shown = alerted(BRAVE);
        let blind = |shown: &mut Shown| {
            shown.now += LOOK;
            shown.tracker.look(shown.now, None, &shown.sound, None);
            shown.microphone()
        };
        assert_eq!(shown.microphone(), Microphone::Held, "before any look");
        assert_eq!(blind(&mut shown), Microphone::Closed);

        shown.for_seconds(0.0, &[], &[]);
        assert_eq!(shown.microphone(), Microphone::Held);
        shown.for_seconds(0.0, &[in_call(BRAVE)], &[]);
        assert_eq!(shown.microphone(), Microphone::Open);
        assert_eq!(blind(&mut shown), Microphone::Held);
        shown.for_seconds(0.0, &[in_call(BRAVE)], &[]);
        assert_eq!(shown.microphone(), Microphone::Open);
    }

    #[test]
    fn an_alerted_app_that_only_holds_the_microphone_doesnt_block_another_call_for_long() {
        let holds = audio(BRAVE, false, true);
        let apps = [holds, in_call(FACETIME)];
        let mut shown = alerted(BRAVE);
        shown.for_seconds(59.0, &apps, &[FACETIME]);
        assert_eq!(shown.call(), None);
        shown.for_seconds(2.0, &apps, &[FACETIME]);
        assert_eq!(shown.call(), Some(FACETIME));
    }

    #[test]
    fn your_side_is_kept_while_the_alerted_app_only_holds_the_microphone() {
        let music = audio(PODCASTS, true, false);
        for beside in [vec![], vec![music]] {
            let playing: &[&str] = if beside.is_empty() { &[] } else { &[PODCASTS] };
            let with = |audio| [vec![audio], beside.clone()].concat();
            let mut shown = alerted(BRAVE);
            for second in 0..300 {
                shown.for_seconds(1.0, &with(audio(BRAVE, false, true)), playing);
                assert_eq!(shown.microphone(), Microphone::Open, "{second}");
                assert_eq!(shown.call(), None);
            }
            shown.for_seconds(1.0, &with(in_call(BRAVE)), playing);
            assert_eq!(shown.call(), Some(BRAVE));
            assert_eq!(shown.microphone(), Microphone::Open);
        }
    }

    #[test]
    fn an_alerted_app_never_asks_about_itself() {
        let muted = [audio(BRAVE, true, false)];
        let mut shown = alerted(BRAVE);
        shown.for_seconds(70.0, &muted, &[BRAVE]);
        assert_eq!(shown.microphone(), Microphone::Closed, "the call is over");
        for _ in 0..20 {
            shown.for_seconds(1.0, &[in_call(BRAVE)], &[BRAVE]);
            assert_eq!(shown.another(), None);
            assert_eq!(shown.call(), Some(BRAVE));
            assert_eq!(shown.microphone(), Microphone::Open);
        }

        let mut shown = alerted(BRAVE);
        shown.for_seconds(70.0, &muted, &[BRAVE]);
        let beside = [muted[0].clone(), in_call(FACETIME)];
        shown.for_seconds(10.0, &beside, &[BRAVE, FACETIME]);
        assert_eq!(shown.another(), Some((FACETIME, true)));
        shown.tracker.keep();
        let both = [in_call(BRAVE), in_call(FACETIME)];
        shown.for_seconds(20.0, &both, &[BRAVE, FACETIME]);
        assert_eq!(shown.another(), None, "it was chosen twice");
        assert_eq!(shown.followed(), Some(BRAVE));
    }

    #[test]
    fn a_call_that_was_silent_from_the_start_asks_beside_a_call_and_not_beside_music() {
        let both = [in_call(ZOOM), in_call(FACETIME)];
        let mut shown = Shown::new();
        shown.for_seconds(20.0, &both, &[ZOOM]);
        assert_eq!(shown.followed(), Some(ZOOM));
        shown.for_seconds(7.0, &both, &[ZOOM, FACETIME]);
        assert_eq!(shown.another(), Some((FACETIME, true)));

        let beside_music = [in_call(ZOOM), audio(PODCASTS, true, false)];
        let mut shown = Shown::new();
        shown
            .for_seconds(60.0, &beside_music, &[PODCASTS])
            .for_seconds(30.0, &beside_music, &[PODCASTS, ZOOM]);
        assert_eq!(shown.another(), None);
        assert_eq!((shown.call(), shown.followed()), (Some(ZOOM), None));
    }

    #[test]
    fn a_sound_from_an_idle_app_never_takes_a_webinar_away() {
        let idle = "com.hnc.Discord";
        for before in [0.0, 600.0] {
            let mut shown = Shown::new();
            shown.for_seconds(before, &[in_call(idle)], &[]);
            let apps = [in_call(idle), audio(BRAVE, true, false)];
            for _ in 0..5 {
                shown
                    .for_seconds(60.0, &apps, &[BRAVE])
                    .for_seconds(3.0, &apps, &[BRAVE, idle])
                    .for_seconds(20.0, &apps, &[BRAVE])
                    .for_seconds(12.0, &apps, &[BRAVE, idle])
                    // A page that reloads, and one the person pauses.
                    .for_seconds(0.2, &[in_call(idle)], &[])
                    .for_seconds(60.0, &apps, &[BRAVE])
                    .for_seconds(20.0, &[in_call(idle)], &[]);
                assert_eq!(shown.followed(), None);
                assert_eq!(shown.another(), None);
            }
            shown.for_seconds(10.0, &[audio(BRAVE, true, false)], &[BRAVE]);
            assert!(!shown.has_ended(), "the webinar goes on");
        }
    }

    #[test]
    fn an_app_whose_tap_never_opens_keeps_no_call_from_being_noticed() {
        let broken = in_call("test.broken");
        for followed in [None, Some(ZOOM)] {
            let mut shown = Shown::new();
            if let Some(app) = followed {
                shown.for_seconds(30.0, &[in_call(app)], &[app]);
            }
            let mut apps = vec![broken.clone(), in_call(FACETIME)];
            apps.extend(followed.map(in_call));
            for second in 0..60 {
                let sounding: &[&str] = if second < 10 { &[] } else { &[FACETIME] };
                shown.for_seconds_unless_broken(1.0, &apps, sounding, "test.broken");
            }
            match followed {
                None => assert_eq!(shown.call(), Some(FACETIME)),
                Some(_) => assert_eq!(shown.another(), Some((FACETIME, true))),
            }
        }
    }

    #[test]
    fn a_broken_playback_probe_cannot_hide_a_second_call_in_the_mix() {
        let apps = [
            in_call(ZOOM),
            in_call(FACETIME),
            audio(PODCASTS, true, false),
        ];
        let mut shown = Shown::new();
        shown.for_seconds_unless_broken(60.0, &apps, &[ZOOM], PODCASTS);
        assert_eq!((shown.call(), shown.followed()), (Some(ZOOM), None));
        assert_eq!(shown.another(), None);

        shown.for_seconds_unless_broken(36.0, &apps, &[ZOOM, FACETIME], PODCASTS);
        assert_eq!(shown.another(), Some((FACETIME, false)));
    }

    #[test]
    fn an_idle_app_whose_tap_no_longer_opens_keeps_no_call_from_being_noticed() {
        let idle = audio(PODCASTS, true, false);
        let mut apps = vec![in_call(BRAVE), idle];
        let mut shown = Shown::new();
        shown.for_seconds(60.0, &apps, &[BRAVE]);
        assert_eq!(shown.followed(), Some(BRAVE));

        apps.push(in_call(FACETIME));
        for second in 0..150 {
            let sounding: &[&str] = if second < 70 { &[] } else { &[FACETIME] };
            shown.for_seconds_unless_broken(1.0, &apps, sounding, PODCASTS);
        }

        assert_eq!(shown.another(), Some((FACETIME, true)));
    }

    /// What an app does for a time after a call began: seconds, sound, and
    /// microphone.
    type Span = (f64, bool, bool);

    #[test]
    fn a_call_ends_only_when_its_app_stops_both_for_long_enough() {
        let cases: [(&str, &[Span], bool, bool); 7] = [
            (
                "a mute that drops both",
                &[(2.0, false, false), (0.0, true, true)],
                false,
                false,
            ),
            (
                "a device change",
                &[(0.2, true, false), (0.2, false, true)],
                false,
                false,
            ),
            (
                "a hang-up, sound last",
                &[(1.2, true, false), (4.2, false, false)],
                true,
                true,
            ),
            (
                "a hang-up that just began",
                &[(1.2, true, false), (2.0, false, false)],
                false,
                false,
            ),
            (
                "a microphone let go of",
                &[(10.0, true, false)],
                false,
                true,
            ),
            ("the sound gone", &[(10.0, false, true)], false, true),
            (
                "a microphone that came back",
                &[(10.0, true, false), (0.0, true, true)],
                false,
                false,
            ),
        ];
        for (name, spans, has_ended, may_be_over) in cases {
            let mut shown = Shown::on_zoom();
            for &(seconds, plays, records) in spans {
                shown.for_seconds(seconds, &[audio(ZOOM, plays, records)], &[]);
            }
            assert_eq!(shown.has_ended(), has_ended, "{name}");
            assert_eq!(shown.may_be_over(), may_be_over, "{name}");
        }
    }

    #[test]
    fn not_over_holds_for_what_the_app_lacked_and_makes_the_rest_a_question() {
        let mut shown = Shown::on_zoom();
        let muted = [audio(ZOOM, true, false)];
        shown.for_seconds(10.0, &muted, &[ZOOM]);
        shown.tracker.go_on(shown.now);
        assert!(!shown.may_be_over());

        shown.for_seconds(10.0, &[], &[]);
        assert!(!shown.has_ended(), "the person said the call goes on");
        assert!(shown.may_be_over());
        shown.tracker.go_on(shown.now);
        shown.for_seconds(60.0, &[], &[]);
        assert!(!shown.may_be_over());

        shown
            .for_seconds(30.0, &[in_call(ZOOM)], &[ZOOM])
            .for_seconds(10.0, &muted, &[ZOOM]);
        assert!(!shown.may_be_over(), "it asked about that before");

        shown
            .for_seconds(30.0, &[in_call(ZOOM)], &[ZOOM])
            .for_seconds(5.0, &[], &[]);
        assert!(shown.has_ended(), "it was whole again before this hang-up");
    }

    #[test]
    fn a_call_the_person_passed_over_stays_passed_over() {
        let both = [in_call(ZOOM), in_call(FACETIME)];
        let mut shown = Shown::on_zoom();
        shown.for_seconds(9.0, &both, &[FACETIME]);
        shown.tracker.keep();

        shown
            .for_seconds(
                2.0,
                &[in_call(ZOOM), audio(FACETIME, true, false)],
                &[FACETIME],
            )
            .for_seconds(30.0, &both, &[FACETIME]);
        assert_eq!(shown.another(), None, "a mute is no new call");
        assert_eq!(shown.followed(), Some(ZOOM));

        shown
            .for_seconds(5.0, &[in_call(ZOOM)], &[ZOOM])
            .for_seconds(9.0, &both, &[FACETIME]);
        assert_eq!(shown.another(), Some((FACETIME, true)));
    }

    #[test]
    fn a_call_that_joins_a_podcast_leaves_the_podcast_to_keep() {
        let podcast = audio(PODCASTS, true, false);
        let mut shown = Shown::new();
        shown.for_seconds(60.0, std::slice::from_ref(&podcast), &[PODCASTS]);
        assert_eq!(shown.followed(), None);

        shown.for_seconds(9.0, &[podcast.clone(), in_call(ZOOM)], &[PODCASTS, ZOOM]);
        assert_eq!(shown.another(), Some((ZOOM, true)));

        shown.tracker.keep();
        shown.for_seconds(9.0, &[podcast, in_call(ZOOM)], &[PODCASTS, ZOOM]);
        assert_eq!(shown.followed(), Some(PODCASTS));
        assert_eq!(shown.another(), None);

        shown.for_seconds(60.0, &[], &[]);
        assert!(!shown.has_ended());
    }

    #[test]
    fn a_podcast_that_stopped_or_had_company_cannot_be_kept() {
        for first in [
            &[audio(PODCASTS, true, false), audio(BRAVE, true, false)][..],
            &[audio(PODCASTS, true, false)],
        ] {
            let mut shown = Shown::new();
            shown
                .for_seconds(60.0, first, &[PODCASTS])
                .for_seconds(9.0, &[in_call(ZOOM)], &[ZOOM]);
            assert_eq!(shown.another(), Some((ZOOM, false)));
        }
    }

    #[test]
    fn a_webinar_that_calls_on_the_person_goes_on_but_a_browser_asks() {
        for (id, followed, another) in
            [(ZOOM, Some(ZOOM), None), (BRAVE, None, Some((BRAVE, true)))]
        {
            let mut shown = Shown::new();
            shown
                .for_seconds(60.0, &[audio(id, true, false)], &[id])
                .for_seconds(9.0, &[in_call(id)], &[id]);
            assert_eq!(shown.followed(), followed, "{id}");
            assert_eq!(shown.another(), another, "{id}");

            shown.tracker.keep();
            assert_eq!(shown.followed(), Some(id), "{id}");
            shown.for_seconds(5.0, &[], &[]);
            assert!(shown.has_ended(), "{id}");
        }
    }

    #[test]
    fn a_session_begun_for_one_app_hears_it_alone_and_passes_over_calls_already_on() {
        let mut shown = Shown::with(CallTracker::following(app(FACETIME)));
        let on_hold = in_call(ZOOM);
        shown.for_seconds(10.0, std::slice::from_ref(&on_hold), &[ZOOM]);
        assert_eq!(shown.followed(), Some(FACETIME));
        assert_eq!(shown.another(), None);
        assert!(!shown.has_ended(), "its call hasn't begun");

        shown.for_seconds(
            10.0,
            &[on_hold.clone(), in_call(FACETIME)],
            &[FACETIME, ZOOM],
        );
        assert_eq!(shown.another(), None);

        shown.for_seconds(5.0, &[on_hold], &[ZOOM]);
        assert!(shown.has_ended());
    }

    #[test]
    fn an_app_that_changes_its_name_is_the_same_app() {
        let mut shown = Shown::on_zoom();
        let mut renamed = in_call(ZOOM);
        renamed.app.name = "Another Name".to_owned();
        shown.for_seconds(10.0, &[renamed], &[ZOOM]);
        assert!(!shown.has_ended());
        assert_eq!(shown.tracker.followed().unwrap().name, ZOOM);
        assert_eq!(shown.another(), None);
    }
}
