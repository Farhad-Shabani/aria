//! Carries system audio into a session's recording, on one timeline, through
//! the device changes that end a tap.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aria_kit::audio::{
    Recording, RecordingReader, RecordingWriter, ResampleError, Resampler, Stopper,
    canonical_duration, canonical_samples,
};
use aria_platform::power;
use aria_platform::system_audio::{self, Heard, SystemAudio};
use aria_primitives::error_chain;
use aria_primitives::thread::raise_scheduling_class;

use super::SystemTranscriptionError;
use super::clock::SessionClock;
use super::openings::{Microphone, Openings};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const REOPEN_INTERVAL: Duration = Duration::from_millis(250);
/// How long a tap may stay lost before the session fails. A session that hears
/// the microphone goes on.
const REOPEN_LIMIT: Duration = Duration::from_secs(30);
/// How long a side may be gone before clients show it as failing.
pub(super) const FAILING_AFTER: Duration = Duration::from_secs(3);
/// How far after the last block the next one may start. A longer gap is missing
/// audio.
const BLOCK_SLACK: Duration = Duration::from_millis(20);
/// Missing audio this long can hold a word, so the transcript says so.
pub(super) const NOTICED_GAP: Duration = Duration::from_secs(1);
/// How much the machine's time asleep must grow to count as a sleep.
pub(super) const SLEPT: Duration = Duration::from_secs(1);
/// Samples that stay below this peak are silence, about -60 dBFS.
const SOUND: f32 = 0.001;
/// Silence recorded where a pause was, so the words around it don't join.
const PAUSE_BREAK: Duration = Duration::from_secs(1);
/// How far behind the clock a lost tap's silence is written. The next tap can
/// still hand over audio this old.
const LOST_BEHIND: Duration = Duration::from_millis(250);

pub struct SystemAudioCapture {
    worker: Option<JoinHandle<Result<(), SystemTranscriptionError>>>,
    gaps: Gaps,
    length: RecordedLength,
    end: CaptureEnd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hears {
    /// The app with this [`App::id`](aria_platform::app_audio::App::id).
    App(String),
    Everything,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listen {
    pub hears: Hears,
    /// The app whose own sound to measure beside that. None of it is recorded.
    pub probe: Option<String>,
}

/// How long a capture heard sound, leaving out silence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sound {
    pub recorded: Duration,
    /// From the app that is probed now, since that began.
    pub probed: Option<(String, Duration)>,
}

/// A session says here what its capture may hear. The capture says here how
/// much it heard.
#[derive(Clone)]
pub struct AudioGate(Arc<Mutex<Gate>>);

struct Gate {
    /// `None` pauses the capture.
    listen: Option<Listen>,
    // Stays set while the tap owns the changes but hasn't published their clock yet.
    closed_at: Option<Duration>,
    changes: VecDeque<Change>,
    version: u64,
    closes_after_sleep: bool,
    sound: Sound,
    openings: Openings,
    is_microphone_failing: bool,
    is_mac_audio_failing: bool,
    has_microphone_audio: bool,
}

impl AudioGate {
    /// With `closes_after_sleep`, the capture pauses itself once the machine
    /// slept, until the session sets the gate again.
    pub fn new(listen: Option<Listen>, closes_after_sleep: bool) -> Self {
        let closed_at = listen.is_none().then(power::time_awake);
        Self(Arc::new(Mutex::new(Gate {
            closed_at,
            listen,
            changes: closed_at
                .into_iter()
                .map(|at| Change { at, hears: None })
                .collect(),
            version: 0,
            closes_after_sleep,
            sound: Sound::default(),
            openings: Openings::default(),
            is_microphone_failing: false,
            is_mac_audio_failing: false,
            has_microphone_audio: false,
        })))
    }

    pub fn set(&self, listen: Option<Listen>, microphone: Microphone, closes_after_sleep: bool) {
        let mut gate = self.lock();
        gate.change(power::time_awake(), listen, microphone);
        gate.closes_after_sleep = closes_after_sleep;
    }

    pub fn is_microphone_failing(&self) -> bool {
        self.lock().is_microphone_failing
    }

    pub(super) fn set_microphone_failing(&self, is_failing: bool) {
        self.lock().is_microphone_failing = is_failing;
    }

    pub fn is_mac_audio_failing(&self) -> bool {
        self.lock().is_mac_audio_failing
    }

    /// Whether the microphone recorded anything that wasn't deleted.
    pub fn has_microphone_audio(&self) -> bool {
        self.lock().has_microphone_audio
    }

    pub fn set_microphone_recorded(&self, has_audio: bool) {
        self.lock().has_microphone_audio = has_audio;
    }

    pub(super) fn set_mac_audio_lost(&self, lost: Option<Instant>) {
        let is_failing = lost.is_some_and(|lost| lost.elapsed() >= FAILING_AFTER);
        self.lock().is_mac_audio_failing = is_failing;
    }

    fn hears_microphone(&self) -> bool {
        self.lock().openings.is_open()
    }

    /// Forgets what ended before `at`. Beyond the returned time a pending pause
    /// can still move microphone audio on the session clock.
    pub(super) fn openings_since(&self, at: Duration) -> (Openings, Duration) {
        let mut gate = self.lock();
        gate.openings.forget_before(at);
        (
            gate.openings.clone(),
            gate.closed_at.unwrap_or(Duration::MAX),
        )
    }

    pub fn listen(&self) -> Option<Listen> {
        self.lock().listen.clone()
    }

    pub fn sound(&self) -> Sound {
        self.lock().sound.clone()
    }

    fn read(&self) -> Reading {
        let asleep = power::time_asleep();
        let mut gate = self.lock();
        Reading {
            listen: gate.listen.clone(),
            resumed_at: Duration::ZERO,
            changes: std::mem::take(&mut gate.changes),
            pause: None,
            asleep,
            version: gate.version,
        }
    }

    fn renew(&self, reading: &mut Reading) -> bool {
        let mut gate = self.lock();
        if gate.version != reading.version {
            reading.listen.clone_from(&gate.listen);
            if reading.changes.is_empty() {
                std::mem::swap(&mut reading.changes, &mut gate.changes);
            } else {
                reading.changes.append(&mut gate.changes);
            }
            reading.version = gate.version;
        }
        gate.closed_at.is_some()
    }

    /// Closes a gate that closes after a sleep, once the machine slept. `now`
    /// is the machine's time asleep so far, and `asleep` what it was at the
    /// last check.
    fn check_sleep(&self, asleep: &mut Duration, now: Duration) {
        if sleep_since(*asleep, now).is_zero() {
            *asleep = now;
            return;
        }
        let mut gate = self.lock();
        if gate.closes_after_sleep {
            // `asleep` stays, so the pause that follows counts the sleep.
            gate.change(power::time_awake(), None, Microphone::Paused);
        } else {
            *asleep = now;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Gate> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn sleep_since(before: Duration, now: Duration) -> Duration {
    let elapsed = now.saturating_sub(before);
    if elapsed >= SLEPT {
        elapsed
    } else {
        Duration::ZERO
    }
}

impl Gate {
    fn change(&mut self, now: Duration, listen: Option<Listen>, microphone: Microphone) {
        self.openings.turn(now, microphone);
        if self.listen != listen {
            if listen.is_none() {
                self.closed_at.get_or_insert(now);
            }
            if (self.closed_at.is_some() || self.listen.is_none())
                && self.listen.as_ref().map(|it| &it.hears) != listen.as_ref().map(|it| &it.hears)
            {
                self.changes.push_back(Change {
                    at: now,
                    hears: listen.as_ref().map(|listen| listen.hears.clone()),
                });
            }
            self.listen = listen;
            self.version += 1;
        }
    }
}

struct Change {
    at: Duration,
    hears: Option<Hears>,
}

struct Reading {
    listen: Option<Listen>,
    resumed_at: Duration,
    changes: VecDeque<Change>,
    pause: Option<Pause>,
    asleep: Duration,
    version: u64,
}

impl Reading {
    fn next_in(
        &mut self,
        heard: Heard,
        sample_rate: u32,
        stop: Option<Duration>,
    ) -> Option<Change> {
        let next = self.changes.front()?;
        // Don't write a trailing pause break if Stop ends this tap mid-pause.
        let from = if next.hears.is_none() {
            self.changes.get(1)?.at
        } else {
            next.at
        };
        if stop.is_some_and(|stop| from >= stop)
            || samples_before(heard, sample_rate, from) == heard.samples
        {
            return None;
        }
        self.changes.pop_front()
    }

    fn advance(&mut self, change: Change, recording: &mut AlignedRecording, gate: &AudioGate) {
        let at = change.at;
        if change.hears.is_none() {
            recording.pause(at);
            gate.set_mac_audio_lost(None);
            self.pause = Some(Pause {
                began: at,
                asleep: self.asleep,
            });
        } else {
            self.resumed_at = at;
            if let Some(pause) = self.pause.take() {
                self.asleep = power::time_asleep();
                let lasted =
                    at.saturating_sub(pause.began) + sleep_since(pause.asleep, self.asleep);
                recording.go_on(at, lasted);
            }
        }
    }

    fn publish(
        &mut self,
        recording: &mut AlignedRecording,
        gate: &AudioGate,
        stop: Option<Duration>,
    ) {
        while let Some(change) = self.changes.pop_front() {
            if stop.is_some_and(|stop| change.at >= stop) {
                break;
            }
            if change.hears.is_none()
                && stop.is_some_and(|stop| self.changes.front().is_none_or(|next| next.at >= stop))
            {
                recording.stop_at(change.at);
                break;
            }
            // If neither side heard the intervening run, keep a single pause.
            if self.pause.is_some()
                && change.hears.is_some()
                && let Some(next) = self.changes.front().filter(|next| next.hears.is_none())
                && stop.is_none_or(|stop| next.at < stop)
            {
                let gate = gate.lock();
                if gate.openings.decided_to(next.at) >= next.at
                    && gate.openings.open_in((change.at, next.at)).next().is_none()
                {
                    self.changes.pop_front();
                    continue;
                }
            }
            self.advance(change, recording, gate);
        }
        let mut gate = gate.lock();
        gate.closed_at = gate
            .changes
            .iter()
            .find(|change| change.hears.is_none())
            .map(|change| change.at);
    }

    fn clip(
        &self,
        heard: Heard,
        sample_rate: u32,
        until: Option<Duration>,
    ) -> Option<(Heard, std::ops::Range<usize>)> {
        if heard.at >= self.resumed_at && until.is_none() {
            return Some((heard, 0..heard.samples));
        }
        let before = |at| samples_before(heard, sample_rate, at);
        let from = before(self.resumed_at);
        let to = until.map_or(heard.samples, before);
        if from >= to {
            return None;
        }
        let kept = Heard {
            at: heard.at + lasting(from, sample_rate),
            samples: to - from,
        };
        Some((kept, from..to))
    }
}

fn samples_before(heard: Heard, sample_rate: u32, at: Duration) -> usize {
    let elapsed = at.saturating_sub(heard.at).as_nanos() * u128::from(sample_rate);
    elapsed.div_ceil(1_000_000_000).min(heard.samples as u128) as usize
}

/// How long a capture's recording is so far, without the time it was paused.
#[derive(Clone, Default)]
pub struct RecordedLength(Arc<Recorded>);

#[derive(Default)]
struct Recorded {
    samples: AtomicU64,
    has_audio: AtomicBool,
    clock: SessionClock,
}

impl RecordedLength {
    pub fn get(&self) -> Duration {
        canonical_duration(self.0.samples.load(Ordering::Relaxed))
    }

    /// Where the recording is now, in samples, also while no audio arrives.
    pub fn recorded_to(&self) -> u64 {
        let written = self.0.samples.load(Ordering::Relaxed);
        let place = self.0.clock.running_place(power::time_awake());
        place.map_or(written, |place| place.max(written))
    }

    /// Whether this capture got any audio, not only gaps.
    pub fn has_audio(&self) -> bool {
        self.0.has_audio.load(Ordering::Relaxed)
    }

    fn set(&self, samples: u64) {
        self.0.samples.store(samples, Ordering::Relaxed);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn of_audio() -> Self {
        let length = Self::default();
        length.set_has_audio();
        length
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn lasting(length: Duration) -> Self {
        let recorded = Self::of_audio();
        recorded.set(canonical_samples(length));
        recorded
    }

    fn set_has_audio(&self) {
        self.0.has_audio.store(true, Ordering::Relaxed);
    }
}

/// Tells when a capture has let go of the audio it recorded from.
#[derive(Clone)]
pub struct CaptureEnd {
    stop: Stopper,
    ended_at: Arc<OnceLock<Duration>>,
}

impl Default for CaptureEnd {
    fn default() -> Self {
        Self {
            stop: Stopper::timed(power::time_awake),
            ended_at: Arc::default(),
        }
    }
}

impl CaptureEnd {
    pub fn wait(&self) {
        self.ended_at.wait();
    }

    pub fn has_come(&self) -> bool {
        self.ended_at.get().is_some()
    }

    pub(super) fn stopped_at(&self) -> Option<Duration> {
        self.stop
            .stopped_at()
            .into_iter()
            .chain(self.ended_at.get().copied())
            .min()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn ended() -> Self {
        let end = Self::default();
        end.set();
        end
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn set(&self) {
        self.ended_at.get_or_init(power::time_awake);
    }
}

/// Ends the capture however its thread does, a panic included.
struct EndsCapture(CaptureEnd);

impl Drop for EndsCapture {
    fn drop(&mut self) {
        self.0.ended_at.get_or_init(power::time_awake);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Gap {
    /// Where it starts, in samples from the recording's start.
    pub(super) at: u64,
    pub(super) lasted: Duration,
    pub(super) kind: GapKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GapKind {
    /// Aria should have recorded it and couldn't. Silence stands in for it.
    Missing,
    /// Aria was not supposed to record it, so the recording goes on right after
    /// it.
    Paused,
}

/// Oldest first. Each clone reads on from where the original stood, at its own
/// pace.
#[derive(Default)]
pub(super) struct Gaps {
    found: Arc<Mutex<Vec<Gap>>>,
    taken: AtomicUsize,
}

impl Clone for Gaps {
    fn clone(&self) -> Self {
        Self {
            found: Arc::clone(&self.found),
            taken: AtomicUsize::new(self.taken.load(Ordering::Relaxed)),
        }
    }
}

impl Gaps {
    pub(super) fn push(&self, gap: Gap) {
        self.lock().push(gap);
    }

    pub(super) fn next_through(&self, at: u64) -> Option<Gap> {
        let next = self.lock().get(self.taken.load(Ordering::Relaxed)).copied();
        let gap = next.filter(|gap| gap.at <= at)?;
        self.taken.fetch_add(1, Ordering::Relaxed);
        Some(gap)
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Gap>> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

type Opened = Result<Option<SystemAudio>, system_audio::Error>;

impl SystemAudioCapture {
    pub fn spawn(gate: AudioGate) -> Result<(Self, RecordingReader), SystemTranscriptionError> {
        let recording = gate.clone();
        let open = move |hears: &Hears, stop: &Stopper| {
            let should_stop = || stop.is_stopped() || recording.lock().closed_at.is_some();
            match hears {
                Hears::App(app) => SystemAudio::open_app(app, should_stop),
                Hears::Everything => SystemAudio::open(should_stop),
            }
        };
        let probing = gate.clone();
        Self::spawn_from(gate, open, move |app, stop| {
            SystemAudio::open_app(app, || {
                let gate = probing.lock();
                stop.is_stopped()
                    || gate.closed_at.is_some()
                    || gate.listen.as_ref().and_then(|it| it.probe.as_deref()) != Some(app)
            })
        })
    }

    fn spawn_from(
        gate: AudioGate,
        mut open: impl FnMut(&Hears, &Stopper) -> Opened + Send + 'static,
        open_probe: impl Fn(&str, &Stopper) -> Opened + Send + Sync + 'static,
    ) -> Result<(Self, RecordingReader), SystemTranscriptionError> {
        let gaps = Gaps::default();
        let length = RecordedLength::default();
        let (found, recorded) = (gaps.clone(), length.clone());
        let (mut capture, recording) = Self::spawn_with(move |writer, stop| {
            let recording = AlignedRecording::new(writer, found, recorded);
            let probe_stop = stop.clone();
            let probe = Probe::new(move |app: &str| open_probe(app, &probe_stop));
            record(|hears| open(hears, &stop), probe, recording, &gate, &stop)
        })?;
        capture.gaps = gaps;
        capture.length = length;
        Ok((capture, recording))
    }

    pub(super) fn spawn_with(
        run: impl FnOnce(RecordingWriter, Stopper) -> Result<(), SystemTranscriptionError>
        + Send
        + 'static,
    ) -> Result<(Self, RecordingReader), SystemTranscriptionError> {
        let (recording, capture) = Recording::open();
        let end = CaptureEnd::default();
        let worker_stop = end.stop.clone();
        let ends = EndsCapture(end.clone());
        let worker = thread::Builder::new()
            .name("aria-system-audio".into())
            .spawn(move || {
                let _ends = ends;
                raise_scheduling_class();
                run(capture, worker_stop)
            })
            .map_err(SystemTranscriptionError::Spawn)?;
        let tap = Self {
            worker: Some(worker),
            gaps: Gaps::default(),
            length: RecordedLength::default(),
            end,
        };
        Ok((tap, recording))
    }

    #[cfg(test)]
    pub(crate) fn spawn_fake(
        outcome: Result<(), SystemTranscriptionError>,
    ) -> Result<(Self, RecordingReader), SystemTranscriptionError> {
        Self::spawn_with(move |writer, _| {
            writer.finish();
            outcome
        })
    }

    pub fn stopper(&self) -> Stopper {
        self.end.stop.clone()
    }

    pub fn end(&self) -> CaptureEnd {
        self.end.clone()
    }

    pub(super) fn gaps(&self) -> Gaps {
        self.gaps.clone()
    }

    pub(super) fn clock(&self) -> SessionClock {
        self.length.0.clock.clone()
    }

    pub fn length(&self) -> RecordedLength {
        self.length.clone()
    }

    pub(crate) fn finish(mut self) -> Result<(), SystemTranscriptionError> {
        self.join()
    }

    fn join(&mut self) -> Result<(), SystemTranscriptionError> {
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| SystemTranscriptionError::CaptureFailed {
                    operation: "capture worker panicked",
                    source: None,
                })?,
            None => Ok(()),
        }
    }
}

impl Drop for SystemAudioCapture {
    fn drop(&mut self) {
        self.stopper().stop();
        if let Err(error) = self.join() {
            tracing::warn!(error = %error_chain(&error), "system-audio capture failed during cleanup");
        }
    }
}

/// Records what `gate` lets it hear until stopped. The first tap must open. A
/// tap lost later is opened again, because a device change ends a tap and not
/// the sound. That stops after [`REOPEN_LIMIT`], unless the microphone is
/// heard.
fn record<P>(
    mut open: impl FnMut(&Hears) -> Opened,
    mut probe: Probe<P>,
    mut recording: AlignedRecording,
    gate: &AudioGate,
    stop: &Stopper,
) -> Result<(), SystemTranscriptionError>
where
    P: Fn(&str) -> Opened + Send + Sync + 'static,
{
    let mut has_opened = false;
    let mut reading = gate.read();
    loop {
        // While paused, `asleep` stays at what it was before the pause.
        if reading.pause.is_none() {
            gate.check_sleep(&mut reading.asleep, power::time_asleep());
        }
        let is_stopped = stop.is_stopped();
        let stopped_at = stop.stopped_at();
        let closed = gate.renew(&mut reading);
        if closed {
            probe.aim(None, gate);
        }
        if closed || !reading.changes.is_empty() {
            reading.publish(&mut recording, gate, stopped_at);
        }
        if is_stopped {
            break;
        }
        if stop.is_stopped() {
            continue;
        }
        let Some(Listen { hears, .. }) = reading.listen.clone() else {
            thread::sleep(POLL_INTERVAL);
            continue;
        };
        // The probe's tap has heard its app all along, so the change loses
        // nothing.
        let opened = match probe.take_tap(&hears) {
            Some(audio) => Ok(Some(audio)),
            None => open(&hears),
        };
        let error = match opened {
            Ok(Some(mut audio)) => {
                has_opened = true;
                let Some(error) = follow(
                    &mut audio,
                    &hears,
                    &mut probe,
                    &mut recording,
                    gate,
                    &mut reading,
                    stop,
                )?
                else {
                    continue;
                };
                error
            }
            Ok(None) => continue,
            Err(error) if !has_opened => return Err(error.into()),
            Err(error) => error,
        };
        // Nobody is to hear this tap now, so its loss fails nothing.
        if stop.is_stopped() || gate.lock().closed_at.is_some() {
            continue;
        }
        let lost = recording.lost.map(|lost| lost.since);
        let reopens = matches!(error, system_audio::Error::Failed { .. })
            && lost.is_none_or(|lost| lost.elapsed() < REOPEN_LIMIT);
        // One side that fails never ends the other.
        if !reopens && !gate.hears_microphone() {
            recording.end_loss(power::time_awake());
            return Err(error.into());
        }
        gate.set_mac_audio_lost(lost);
        if lost.is_some() {
            recording.fill_loss();
            thread::sleep(REOPEN_INTERVAL);
        } else {
            tracing::warn!(error = %error_chain(&error), "system audio was lost; opening it again");
            recording.begin_loss(power::time_awake());
        }
    }
    recording.end_loss(stop.stopped_at().unwrap_or_else(power::time_awake));
    recording.writer.finish();
    Ok(())
}

/// Returns why the tap was lost, or `None` once the capture stops or is to hear
/// something else.
fn follow<P>(
    audio: &mut SystemAudio,
    hears: &Hears,
    probe: &mut Probe<P>,
    recording: &mut AlignedRecording,
    gate: &AudioGate,
    reading: &mut Reading,
    stop: &Stopper,
) -> Result<Option<system_audio::Error>, SystemTranscriptionError>
where
    P: Fn(&str) -> Opened + Send + Sync + 'static,
{
    let mut samples = [0.0; 1_024];
    let mut span = None;
    let sample_rate = audio.sample_rate();
    let mut stopped = None;
    let mut authorized = true;
    loop {
        gate.check_sleep(&mut reading.asleep, power::time_asleep());
        // A stopped tap never hears again, also when the gate opens before its
        // last blocks are read.
        if stopped.is_none() {
            let closed = gate.renew(reading);
            let listen = reading.listen.as_ref().filter(|listen| {
                !closed
                    && reading.changes.is_empty()
                    && listen.hears == *hears
                    && !stop.is_stopped()
            });
            if let Some(listen) = listen {
                probe.aim(listen.probe.as_deref(), gate);
            } else {
                stopped = Some(audio.stop());
            }
        }
        let next = audio.read(&mut samples);
        // Refreshing either tap can block, even during an app switch.
        gate.renew(reading);
        let stopped_at = stop.stopped_at();
        match next {
            Ok(Some(heard)) => loop {
                let until = reading
                    .changes
                    .front()
                    .map(|change| change.at)
                    .into_iter()
                    .chain(stopped_at)
                    .min();
                if authorized && let Some((kept, range)) = reading.clip(heard, sample_rate, until) {
                    recording.hear(&mut span, kept, &samples[range], sample_rate, gate)?;
                }
                let Some(change) = reading.next_in(heard, sample_rate, stopped_at) else {
                    break;
                };
                recording.end(span.take())?;
                if change.hears.is_none() {
                    probe.aim(None, gate);
                }
                authorized = change.hears.as_ref() == Some(hears);
                reading.advance(change, recording, gate);
            },
            Ok(None) => {
                if let Some(result) = stopped {
                    break recording.end(span).map(|()| result.err());
                }
                if stopped_at.is_some() || !reading.changes.is_empty() {
                    continue;
                }
                recording.fill_loss();
                thread::sleep(POLL_INTERVAL);
            }
            Err(error) => break recording.end(span).map(|()| Some(error)),
        }
    }
}

struct Probe<P> {
    open: Arc<P>,
    app: Option<String>,
    tap: ProbeTap,
    heard: Duration,
    retry_after: Duration,
}

enum ProbeTap {
    Closed,
    /// It opens on a thread of its own, because the recording can't wait.
    Opening(mpsc::Receiver<Opened>),
    Open(SystemAudio),
    Failed(Instant),
}

impl<P> Probe<P>
where
    P: Fn(&str) -> Opened + Send + Sync + 'static,
{
    fn new(open: P) -> Self {
        Self {
            open: Arc::new(open),
            app: None,
            tap: ProbeTap::Closed,
            heard: Duration::ZERO,
            retry_after: REOPEN_INTERVAL,
        }
    }

    fn aim(&mut self, app: Option<&str>, gate: &AudioGate) {
        if self.app.as_deref() != app {
            self.app = app.map(str::to_owned);
            self.retry_after = REOPEN_INTERVAL;
            self.open();
        }
        match &mut self.tap {
            ProbeTap::Opening(opened) => match opened.try_recv() {
                Ok(Ok(Some(audio))) => self.tap = ProbeTap::Open(audio),
                Ok(Ok(None)) => {
                    self.app = None;
                    self.tap = ProbeTap::Closed;
                }
                Ok(Err(error)) => self.fail(&error),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.tap = ProbeTap::Failed(Instant::now());
                }
            },
            ProbeTap::Open(audio) => match loudness(audio) {
                Ok(more) => self.heard += more,
                Err(error) => self.fail(&error),
            },
            ProbeTap::Failed(at) if at.elapsed() >= self.retry_after => {
                self.retry_after = (self.retry_after * 2).min(REOPEN_LIMIT);
                self.open();
            }
            ProbeTap::Closed | ProbeTap::Failed(_) => {}
        }
        let is_open = matches!(self.tap, ProbeTap::Open(_));
        gate.lock().sound.probed = self
            .app
            .as_ref()
            .filter(|_| is_open)
            .map(|app| (app.clone(), self.heard));
    }

    fn take_tap(&mut self, hears: &Hears) -> Option<SystemAudio> {
        let is_same = matches!(hears, Hears::App(app) if self.app.as_ref() == Some(app));
        if !is_same || !matches!(self.tap, ProbeTap::Open(_)) {
            return None;
        }
        self.app = None;
        match std::mem::replace(&mut self.tap, ProbeTap::Closed) {
            ProbeTap::Open(audio) => Some(audio),
            ProbeTap::Closed | ProbeTap::Opening(_) | ProbeTap::Failed(_) => None,
        }
    }

    fn open(&mut self) {
        self.heard = Duration::ZERO;
        let last = std::mem::replace(&mut self.tap, ProbeTap::Closed);
        let app = self.app.clone();
        let open = Arc::clone(&self.open);
        let (send, opened) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("aria-audio-probe".into())
            .spawn(move || {
                // Closing a tap can take as long as opening one.
                drop(last);
                if let Some(app) = app {
                    let _ = send.send(open(&app));
                }
            });
        if self.app.is_some() {
            self.tap = match spawned {
                Ok(_) => ProbeTap::Opening(opened),
                Err(_) => ProbeTap::Failed(Instant::now()),
            };
        }
    }

    fn fail(&mut self, error: &system_audio::Error) {
        tracing::debug!(error = %error_chain(error), "an app's own sound can't be measured");
        self.tap = ProbeTap::Failed(Instant::now());
    }
}

fn loudness(audio: &mut SystemAudio) -> Result<Duration, system_audio::Error> {
    let mut samples = [0.0; 1_024];
    let sample_rate = audio.sample_rate();
    let mut loud = Duration::ZERO;
    while let Some(heard) = audio.read(&mut samples)? {
        loud += sound_in(&samples[..heard.samples], sample_rate).unwrap_or_default();
    }
    Ok(loud)
}

fn sound_in(samples: &[f32], sample_rate: u32) -> Option<Duration> {
    samples
        .iter()
        .any(|sample| sample.abs() >= SOUND)
        .then(|| lasting(samples.len(), sample_rate))
}

struct Pause {
    began: Duration,
    /// The machine's time asleep before the pause. A sleep that caused the
    /// pause is not in it yet.
    asleep: Duration,
}

/// Writes audio where the host clock puts it, so missing audio leaves silence
/// and not a shorter recording. A pause leaves only [`PAUSE_BREAK`] of silence.
struct AlignedRecording {
    writer: RecordingWriter,
    /// Starts with the first audio, and stands still while paused.
    clock: SessionClock,
    written: u64,
    gaps: Gaps,
    length: RecordedLength,
    lost: Option<Loss>,
}

/// Goes on until the next audio, so a tap that opens and fails at once doesn't
/// start another.
#[derive(Clone, Copy)]
struct Loss {
    since: Instant,
    at: Duration,
    /// Where it began in the recording. The silence for it is written past
    /// here.
    from: u64,
}

struct OpenSpan {
    resampler: Resampler,
    sample_rate: u32,
    heard_from: Duration,
    /// Samples at the tap's own rate.
    heard: u64,
}

impl OpenSpan {
    fn heard_to(&self) -> Duration {
        self.heard_from + Duration::from_secs_f64(self.heard as f64 / f64::from(self.sample_rate))
    }
}

impl AlignedRecording {
    fn new(writer: RecordingWriter, gaps: Gaps, length: RecordedLength) -> Self {
        Self {
            writer,
            clock: length.0.clock.clone(),
            written: 0,
            gaps,
            length,
            lost: None,
        }
    }

    fn has(&self, heard: &Heard, sample_rate: u32) -> bool {
        let lasted = lasting(heard.samples, sample_rate);
        self.clock
            .running_place(heard.at + lasted)
            .is_some_and(|place| place <= self.written)
    }

    fn hear(
        &mut self,
        span: &mut Option<OpenSpan>,
        heard: Heard,
        samples: &[f32],
        sample_rate: u32,
        gate: &AudioGate,
    ) -> Result<(), SystemTranscriptionError> {
        if span.is_none() && self.has(&heard, sample_rate) {
            return Ok(());
        }
        if self.lost.is_some() {
            gate.set_mac_audio_lost(None);
        }
        let span = match span {
            Some(span) => span,
            None => span.insert(self.begin(heard.at, sample_rate)?),
        };
        self.push(span, heard.at, samples)?;
        if let Some(lasted) = sound_in(samples, sample_rate) {
            gate.lock().sound.recorded += lasted;
        }
        Ok(())
    }

    fn begin(
        &mut self,
        at: Duration,
        sample_rate: u32,
    ) -> Result<OpenSpan, SystemTranscriptionError> {
        let written = self.written;
        let lost = self.lost.take();
        let from = lost.map_or(written, |lost| lost.from);
        let place = match self.clock.running_place(at) {
            Some(place) => place,
            None => {
                let missed = lost.map_or(Duration::ZERO, |lost| at.saturating_sub(lost.at));
                self.clock.start(at.saturating_sub(missed), from);
                from + canonical_samples(missed)
            }
        };
        let missing = canonical_duration(place.saturating_sub(from));
        self.note(from, missing, GapKind::Missing);
        self.write_silence(place.saturating_sub(written));
        Ok(OpenSpan {
            resampler: Resampler::new(sample_rate).map_err(resample_failure)?,
            sample_rate,
            heard_from: at + canonical_duration(written.saturating_sub(place)),
            heard: 0,
        })
    }

    fn push(
        &mut self,
        span: &mut OpenSpan,
        at: Duration,
        samples: &[f32],
    ) -> Result<(), SystemTranscriptionError> {
        let heard_to = span.heard_to();
        let missing = at.saturating_sub(heard_to);
        if missing >= BLOCK_SLACK {
            let from = self.clock.running_place(heard_to).unwrap_or(self.written);
            self.note(from, missing, GapKind::Missing);
            let count = (missing.as_secs_f64() * f64::from(span.sample_rate)).round() as u64;
            for block in silence(count) {
                self.resample(&mut span.resampler, block)?;
            }
            span.heard += count;
        }
        // A device clock that runs fast gets ahead of the session's.
        let ahead = heard_to.saturating_sub(at);
        let samples = if ahead >= BLOCK_SLACK {
            let extra = (ahead.as_secs_f64() * f64::from(span.sample_rate)).round() as usize;
            &samples[extra.min(samples.len())..]
        } else {
            samples
        };
        self.resample(&mut span.resampler, samples)?;
        span.heard += samples.len() as u64;
        self.length.set_has_audio();
        Ok(())
    }

    fn end(&mut self, span: Option<OpenSpan>) -> Result<(), SystemTranscriptionError> {
        let Some(span) = span else {
            return Ok(());
        };
        span.resampler
            .finish(|block| self.write(block))
            .map_err(resample_failure)
    }

    fn stop_at(&mut self, at: Duration) -> u64 {
        let to = self.end_loss(at);
        let place = self.clock.stop_at(at).unwrap_or(to);
        if place > to {
            self.note(to, canonical_duration(place - to), GapKind::Missing);
        }
        to.max(place)
    }

    fn pause(&mut self, at: Duration) {
        let to = self.stop_at(at);
        self.write_silence(to + canonical_samples(PAUSE_BREAK) - self.written);
    }

    /// Starts the clock at once, because the other side needs it even while
    /// this one can't be heard.
    fn go_on(&mut self, at: Duration, lasted: Duration) {
        self.note(self.written, lasted, GapKind::Paused);
        self.clock.start(at, self.written);
        self.begin_loss(at);
    }

    fn begin_loss(&mut self, at: Duration) {
        self.lost = Some(Loss {
            since: Instant::now(),
            at,
            from: self.written,
        });
    }

    fn fill_loss(&mut self) {
        let Some(Loss { at, from, .. }) = self.lost else {
            return;
        };
        let lasted = power::time_awake()
            .saturating_sub(at)
            .saturating_sub(LOST_BEHIND);
        let to = from + canonical_samples(lasted);
        self.write_silence(to.saturating_sub(self.written));
    }

    /// Returns how far the recording goes with what was lost at its end.
    fn end_loss(&mut self, until: Duration) -> u64 {
        let Some(Loss { at, from, .. }) = self.lost.take() else {
            return self.written;
        };
        let lasted = until.saturating_sub(at);
        self.note(from, lasted, GapKind::Missing);
        self.written.max(from + canonical_samples(lasted))
    }

    fn resample(
        &mut self,
        resampler: &mut Resampler,
        samples: &[f32],
    ) -> Result<(), SystemTranscriptionError> {
        resampler
            .push(samples, |block| self.write(block))
            .map_err(resample_failure)
    }

    fn write_silence(&mut self, samples: u64) {
        for block in silence(samples) {
            self.write(block);
        }
    }

    fn write(&mut self, samples: &[f32]) {
        self.writer.push(samples);
        self.written += samples.len() as u64;
        self.length.set(self.written);
    }

    fn note(&self, at: u64, lasted: Duration, kind: GapKind) {
        if lasted >= NOTICED_GAP {
            self.gaps.push(Gap { at, lasted, kind });
        }
    }
}

pub(super) fn lasting(samples: usize, sample_rate: u32) -> Duration {
    Duration::from_secs_f64(samples as f64 / f64::from(sample_rate))
}

pub(super) fn silence(samples: u64) -> impl Iterator<Item = &'static [f32]> {
    static BLOCK: [f32; 1_024] = [0.0; 1_024];
    let blocks = samples / BLOCK.len() as u64;
    let rest = (samples % BLOCK.len() as u64) as usize;
    (0..blocks)
        .map(|_| &BLOCK[..])
        .chain(std::iter::once(&BLOCK[..rest]))
}

impl From<system_audio::Error> for SystemTranscriptionError {
    fn from(error: system_audio::Error) -> Self {
        match error {
            system_audio::Error::UnsupportedOs => Self::UnsupportedOs,
            system_audio::Error::PermissionDenied => Self::PermissionDenied,
            system_audio::Error::Failed { operation, source } => {
                Self::CaptureFailed { operation, source }
            }
        }
    }
}

fn resample_failure(error: ResampleError) -> SystemTranscriptionError {
    SystemTranscriptionError::CaptureFailed {
        operation: "resample",
        source: Some(Box::new(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aria_kit::audio::{CANONICAL_SAMPLE_RATE, canonical_duration};
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    type Step = Result<(Duration, Vec<f32>), system_audio::Error>;

    impl Sound {
        pub(in super::super) fn of(&self, app: &str) -> Duration {
            self.probed
                .as_ref()
                .filter(|(probed, _)| probed == app)
                .map_or(Duration::ZERO, |(_, heard)| *heard)
        }
    }

    const SECOND: usize = CANONICAL_SAMPLE_RATE as usize;

    /// `seconds` of `level`, heard from `at` on a clock with no known start.
    fn heard(at: f64, seconds: f64, level: f32) -> Vec<Step> {
        let start = Duration::from_secs(1_000) + Duration::from_secs_f64(at);
        let block = SECOND / 100;
        (0..(seconds * 100.0).round() as u32)
            .map(|index| {
                Ok((
                    start + index * Duration::from_millis(10),
                    vec![level; block],
                ))
            })
            .collect()
    }

    /// The same, from now on, for a tap that opens after a pause.
    fn heard_now(seconds: f64, level: f32) -> Vec<Step> {
        heard_from(power::time_awake(), seconds, level)
    }

    fn heard_from(start: Duration, seconds: f64, level: f32) -> Vec<Step> {
        let from = heard(0.0, seconds, level);
        from.into_iter()
            .zip(0..)
            .map(|(step, index)| {
                step.map(|(_, samples)| (start + index * Duration::from_millis(10), samples))
            })
            .collect()
    }

    fn is_about(lasted: Duration, expected: Duration) -> bool {
        lasted.abs_diff(expected) < Duration::from_millis(200)
    }

    fn lost() -> system_audio::Error {
        system_audio::Error::Failed {
            operation: "the format changed",
            source: None,
        }
    }

    const ZOOM: &str = "us.zoom.xos";

    fn listen(hears: Hears, probe: Option<&str>) -> Option<Listen> {
        Some(Listen {
            hears,
            probe: probe.map(str::to_owned),
        })
    }

    fn open_gate(hears: Hears) -> AudioGate {
        AudioGate::new(listen(hears, None), false)
    }

    fn missing(at: usize, lasted: Duration) -> Gap {
        Gap {
            at: at as u64,
            lasted,
            kind: GapKind::Missing,
        }
    }

    fn spawn(
        gate: &AudioGate,
        mut open: impl FnMut(&Hears) -> Result<SystemAudio, system_audio::Error> + Send + 'static,
    ) -> (SystemAudioCapture, RecordingReader) {
        SystemAudioCapture::spawn_from(
            gate.clone(),
            move |hears, _| open(hears).map(Some),
            |app, _| no_probe(app),
        )
        .unwrap()
    }

    fn no_probe(app: &str) -> Opened {
        panic!("nobody asked to probe {app}")
    }

    fn wait_until(mut is_met: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !is_met() {
            assert!(Instant::now() < deadline, "it never came");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn recorded(
        taps: Vec<Result<Vec<Step>, system_audio::Error>>,
        samples: usize,
    ) -> (Vec<f32>, Vec<Gap>) {
        let mut taps = taps.into_iter();
        let (capture, mut recording) = spawn(&open_gate(Hears::Everything), move |_| {
            taps.next()
                .expect("no more taps were needed")
                .map(SystemAudio::scripted)
        });
        let gaps = capture.gaps();
        wait_until(|| recording.duration() >= canonical_duration(samples as u64));
        capture.stopper().stop();
        capture.finish().unwrap();
        recording.fill().unwrap();
        let found = std::iter::from_fn(|| gaps.next_through(u64::MAX)).collect();
        (recording.samples().to_vec(), found)
    }

    #[test]
    fn a_lost_tap_opens_again_with_silence_for_the_time_between() {
        let mut first = heard(0.0, 1.0, 0.5);
        first.push(Err(lost()));

        let (samples, gaps) = recorded(
            vec![Ok(first), Err(lost()), Ok(heard(3.0, 1.0, 0.25))],
            4 * SECOND,
        );

        assert_eq!(samples.len(), 4 * SECOND);
        assert!(samples[..SECOND].iter().all(|&sample| sample == 0.5));
        assert!(samples[SECOND..3 * SECOND].iter().all(|&s| s == 0.0));
        assert!(samples[3 * SECOND..].iter().all(|&sample| sample == 0.25));
        assert_eq!(gaps, [missing(SECOND, Duration::from_secs(2))]);
    }

    #[test]
    fn silence_is_written_while_a_tap_is_lost_and_marked_from_where_it_began() {
        let start = power::time_awake().saturating_sub(Duration::from_secs(1));
        let mut first = heard_from(start, 1.0, 0.5);
        first.push(Err(lost()));
        let mut first = Some(first);
        let is_back = Arc::new(AtomicBool::new(false));
        let back = Arc::clone(&is_back);
        let (capture, mut recording) = spawn(&open_gate(Hears::Everything), move |_| {
            match first.take() {
                Some(first) => Ok(first),
                None if back.load(Ordering::Relaxed) => Ok(heard_now(1.0, 0.25)),
                None => Err(lost()),
            }
            .map(SystemAudio::scripted)
        });
        let (length, gaps) = (capture.length(), capture.gaps());
        wait_until(|| length.get() >= Duration::from_millis(2_200));

        is_back.store(true, Ordering::Relaxed);
        wait_until(|| length.get() >= Duration::from_millis(3_200));
        capture.stopper().stop();
        capture.finish().unwrap();

        recording.fill().unwrap();
        let samples = recording.samples();
        let back_at = samples.iter().position(|&sample| sample == 0.25).unwrap();
        assert!(samples[SECOND..back_at].iter().all(|&sample| sample == 0.0));
        let gap = gaps.next_through(u64::MAX).unwrap();
        assert_eq!((gap.at, gap.kind), (SECOND as u64, GapKind::Missing));
        assert_eq!(canonical_samples(gap.lasted), (back_at - SECOND) as u64);
        assert_eq!(gaps.next_through(u64::MAX), None);
    }

    #[test]
    fn a_pause_cuts_what_plays_after_it_and_an_app_switch_cuts_nothing() {
        for (after, blocks) in [(None, 1), (listen(Hears::App(ZOOM.to_owned()), None), 2)] {
            let gate = open_gate(Hears::Everything);
            let turned = gate.clone();
            let mut is_first = true;
            let (capture, mut recording) = spawn(&gate, move |_| {
                if !std::mem::take(&mut is_first) {
                    return Ok(SystemAudio::scripted([]));
                }
                let block = Duration::from_millis(10);
                let before = power::time_awake().saturating_sub(block);
                turned.set(after.clone(), Microphone::Closed, false);
                Ok(SystemAudio::scripted([
                    Ok((before, vec![0.5; SECOND / 100])),
                    Ok((power::time_awake(), vec![0.5; SECOND / 100])),
                ]))
            });
            wait_until(|| recording.written() > 0);
            thread::sleep(5 * POLL_INTERVAL);
            capture.stopper().stop();
            capture.finish().unwrap();
            recording.fill().unwrap();
            let loud = recording.samples().iter().filter(|&&s| s == 0.5).count();
            assert_eq!(loud, blocks * SECOND / 100);
        }
    }

    #[test]
    fn pauses_during_open_cut_the_old_tap_and_restart_the_same_target() {
        let gate = open_gate(Hears::Everything);
        let turned = gate.clone();
        let resume = power::time_awake() - Duration::from_millis(10);
        let pause = resume - Duration::from_secs(5);
        let half = canonical_duration(2);
        let (reopened, opens) = mpsc::channel();
        let mut first = true;
        let (capture, mut reader) = spawn(&gate, move |hears| {
            assert_eq!(*hears, Hears::Everything);
            if !std::mem::take(&mut first) {
                reopened.send(()).unwrap();
                return Ok(SystemAudio::scripted([Ok((
                    resume - half,
                    vec![0.75, 0.75, 0.25, 0.25],
                ))]));
            }
            let mut gate = turned.lock();
            for offset in [0, 3] {
                let at = pause + Duration::from_secs(offset);
                gate.change(at, None, Microphone::Paused);
                gate.change(
                    at + Duration::from_secs(2),
                    listen(Hears::Everything, None),
                    Microphone::Closed,
                );
            }
            Ok(SystemAudio::scripted([
                Ok((pause - half, vec![0.5, 0.5, 0.75, 0.75])),
                Ok((pause + half, vec![0.75; 4])),
            ]))
        });
        let gaps = capture.gaps();
        opens.recv_timeout(Duration::from_secs(1)).unwrap();
        capture.stopper().stop();
        capture.finish().unwrap();

        reader.fill().unwrap();
        let samples = reader.samples();
        assert_eq!(&samples[..2], &[0.5, 0.5]);
        assert!(samples[2..SECOND + 2].iter().all(|&s| s == 0.0));
        assert_eq!(&samples[SECOND + 2..], &[0.25, 0.25]);
        assert_eq!(gate.sound().recorded, 2 * half);
        let gap = gaps.next_through(u64::MAX).unwrap();
        assert_eq!((gap.kind, gap.lasted), (GapKind::Paused, resume - pause));
    }

    #[test]
    fn a_pause_fences_the_microphone_until_the_tap_publishes_the_clock() {
        let gate = open_gate(Hears::Everything);
        let pause = Duration::from_secs(10);
        let resume = Duration::from_millis(10_300);
        gate.lock().change(pause, None, Microphone::Paused);
        gate.lock()
            .change(resume, listen(Hears::Everything, None), Microphone::Open);
        let mut reading = gate.read();
        let (openings, stable_through) = gate.openings_since(Duration::ZERO);
        assert!(openings.is_open());
        assert_eq!(stable_through, pause);

        let (_reader, writer) = Recording::open();
        let mut recording =
            AlignedRecording::new(writer, Gaps::default(), RecordedLength::default());
        recording.clock.start(Duration::ZERO, 0);
        let later = Duration::from_secs(12);
        gate.lock().change(later, None, Microphone::Paused);
        reading.publish(&mut recording, &gate, None);
        assert_eq!(gate.openings_since(Duration::ZERO).1, later);
        assert_eq!(
            recording.gaps.next_through(u64::MAX),
            Some(missing(0, pause))
        );
        assert_eq!(
            recording.clock.running_place(resume),
            Some(canonical_samples(pause + PAUSE_BREAK))
        );
        gate.renew(&mut reading);
        reading.publish(&mut recording, &gate, None);
        assert_eq!(recording.clock.known_to(), later);
        assert_eq!(gate.openings_since(Duration::ZERO).1, Duration::MAX);
    }

    #[test]
    fn stop_drains_every_authorized_part_of_a_block_across_pauses_and_target_changes() {
        let gate = open_gate(Hears::Everything);
        let (mut reader, writer) = Recording::open();
        let stop = Stopper::timed(|| Duration::from_secs(10));
        let at = |index: u64| Duration::from_secs(10) - canonical_duration(12 - index);
        let clock = RecordedLength::default();
        record(
            |_| {
                let mut pending = gate.lock();
                pending.change(at(2), None, Microphone::Paused);
                pending.change(at(4), listen(Hears::Everything, None), Microphone::Open);
                pending.change(at(6), None, Microphone::Paused);
                pending.change(
                    at(7),
                    listen(Hears::App(ZOOM.to_owned()), None),
                    Microphone::Open,
                );
                pending.change(at(9), listen(Hears::Everything, None), Microphone::Open);
                stop.stop();
                Ok(Some(SystemAudio::scripted([
                    Ok((at(0), vec![0.5, 0.5, 0.9, 0.9, 0.25, 0.25, 0.9, 0.9])),
                    Ok((at(8), vec![0.9, 0.75, 0.75, 0.75, 0.9])),
                ])))
            },
            Probe::new(no_probe),
            AlignedRecording::new(writer, Gaps::default(), clock.clone()),
            &gate,
            &stop,
        )
        .unwrap();
        reader.fill().unwrap();
        let audio = reader.samples();
        assert_eq!(&audio[..2], &[0.5; 2]);
        assert!(audio[2..SECOND + 2].iter().all(|&s| s == 0.0));
        assert_eq!(&audio[SECOND + 2..SECOND + 4], &[0.25; 2]);
        assert!(audio[SECOND + 4..2 * SECOND + 6].iter().all(|&s| s == 0.0));
        assert_eq!(&audio[2 * SECOND + 6..], &[0.75; 3]);
        assert_eq!(gate.sound().recorded, canonical_duration(7));
        assert_eq!(gate.openings_since(Duration::ZERO).1, Duration::MAX);
        let runs = clock.0.clock.placed((at(0), at(12)));
        assert_eq!(
            runs.iter()
                .map(|run| (run.from, run.to))
                .collect::<Vec<_>>(),
            [(at(0), at(2)), (at(4), at(6)), (at(7), at(12))]
        );
    }

    #[test]
    fn a_stop_during_open_keeps_only_samples_before_the_request() {
        let (opening, opened) = mpsc::channel();
        let (release, pending) = mpsc::channel::<Duration>();
        let (capture, mut recording) = spawn(&open_gate(Hears::Everything), move |_| {
            opening.send(()).unwrap();
            let cutoff = pending.recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(SystemAudio::scripted([
                Ok((cutoff - canonical_duration(4), vec![0.5; 2])),
                Ok((cutoff - canonical_duration(2), vec![0.5, 0.5, 0.75, 0.75])),
                Ok((cutoff + canonical_duration(2), vec![0.75; 2])),
            ]))
        });
        opened.recv_timeout(Duration::from_secs(1)).unwrap();
        let end = capture.end();
        assert_eq!(end.stopped_at(), None);
        let before = power::time_awake();
        capture.stopper().stop();
        let cutoff = end.stopped_at().unwrap();
        assert!((before..=power::time_awake()).contains(&cutoff));
        assert!(!end.has_come());
        release.send(cutoff).unwrap();
        capture.finish().unwrap();
        assert!(end.has_come());
        assert_eq!(end.stopped_at(), Some(cutoff));
        recording.fill().unwrap();
        assert_eq!(recording.samples(), &[0.5; 4]);
    }

    #[test]
    fn a_pause_that_ends_before_the_last_blocks_are_read_opens_a_new_tap() {
        let gate = open_gate(Hears::Everything);
        let turned = gate.clone();
        let opened = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&opened);
        let (capture, recording) = spawn(&gate, move |_| {
            if counted.fetch_add(1, Ordering::Relaxed) > 0 {
                return Ok(SystemAudio::scripted([]));
            }
            let count = 100_000;
            let began = power::time_awake().saturating_sub(canonical_duration(count));
            turned.set(None, Microphone::Paused, false);
            Ok(SystemAudio::scripted((0..count).map(|index| {
                Ok((began + canonical_duration(index), vec![0.5]))
            })))
        });
        wait_until(|| recording.written() > 0);
        gate.set(listen(Hears::Everything, None), Microphone::Closed, false);

        wait_until(|| opened.load(Ordering::Relaxed) == 2);
        capture.stopper().stop();
        capture.finish().unwrap();
    }

    #[test]
    fn a_device_clock_that_runs_fast_or_slow_never_drifts_from_the_session() {
        for drift in [-0.0005, 0.0005] {
            let (reader, writer) = Recording::open();
            let mut recording =
                AlignedRecording::new(writer, Gaps::default(), RecordedLength::default());
            let at = |index: u32| {
                let into = f64::from(index) * 0.01 * (1.0 - drift);
                Duration::from_secs(1_000) + Duration::from_secs_f64(into)
            };
            let block = vec![0.5; SECOND / 100];
            let mut span = recording.begin(at(0), CANONICAL_SAMPLE_RATE).unwrap();
            for index in 0..60_000 {
                if index % 6_000 == 0 {
                    recording.end(Some(span)).unwrap();
                    span = recording.begin(at(index), CANONICAL_SAMPLE_RATE).unwrap();
                }
                recording.push(&mut span, at(index), &block).unwrap();
            }
            recording.end(Some(span)).unwrap();
            let off = reader
                .written()
                .abs_diff(canonical_samples(at(60_000) - at(0)));
            assert!(off <= 2 * canonical_samples(BLOCK_SLACK), "{drift}: {off}");
        }
    }

    #[test]
    fn a_break_too_short_to_notice_keeps_the_timeline_and_marks_nothing() {
        let mut first = heard(0.0, 1.0, 0.5);
        first.push(Err(lost()));

        let (samples, gaps) = recorded(
            vec![Ok(first), Ok(heard(1.04, 1.0, 0.25))],
            2 * SECOND + SECOND / 25,
        );

        assert_eq!(samples.len(), 2 * SECOND + SECOND / 25);
        assert_eq!(gaps, []);
    }

    #[test]
    fn blocks_missing_from_one_tap_leave_silence_in_their_place() {
        let mut steps = heard(0.0, 1.0, 0.5);
        steps.extend(heard(2.5, 1.0, 0.25));

        let (samples, gaps) = recorded(vec![Ok(steps)], 7 * SECOND / 2);

        assert_eq!(samples.len(), 7 * SECOND / 2);
        assert!(samples[SECOND..5 * SECOND / 2].iter().all(|&s| s == 0.0));
        assert_eq!(gaps, [missing(SECOND, Duration::from_millis(1_500))]);
    }

    #[test]
    fn a_pause_adds_no_time_and_marks_how_long_it_lasted() {
        let (opened, opens) = mpsc::channel();
        let mut is_first = true;
        let gate = open_gate(Hears::Everything);
        let (capture, mut recording) = spawn(&gate, move |hears| {
            opened.send(hears.clone()).unwrap();
            Ok(SystemAudio::scripted(match std::mem::take(&mut is_first) {
                true => heard_now(1.0, 0.5),
                false => heard_now(1.0, 0.25),
            }))
        });
        let length = capture.length();
        wait_until(|| length.get() == Duration::from_secs(1));

        gate.set(None, Microphone::Closed, false);
        wait_until(|| length.get() == Duration::from_secs(1) + PAUSE_BREAK);
        thread::sleep(NOTICED_GAP);
        assert_eq!(length.get(), Duration::from_secs(1) + PAUSE_BREAK);
        gate.set(
            listen(Hears::App(ZOOM.to_owned()), None),
            Microphone::Closed,
            false,
        );
        wait_until(|| length.get() >= Duration::from_secs(2) + PAUSE_BREAK);

        let gaps = capture.gaps();
        capture.stopper().stop();
        capture.finish().unwrap();
        recording.fill().unwrap();
        let samples = recording.samples();
        let lasted = canonical_duration(samples.len() as u64);
        assert!(is_about(lasted, Duration::from_secs(3)), "{lasted:?}");
        assert!(samples[..SECOND].iter().all(|&sample| sample == 0.5));
        assert!(samples[SECOND..2 * SECOND].iter().all(|&s| s == 0.0));
        let after = samples.len() - SECOND;
        assert!(samples[after..].iter().all(|&sample| sample == 0.25));
        let gap = gaps.next_through(u64::MAX).unwrap();
        assert_eq!((gap.at, gap.kind), (2 * SECOND as u64, GapKind::Paused));
        assert!(gap.lasted >= NOTICED_GAP && gap.lasted < Duration::from_secs(9));
        assert_eq!(gaps.next_through(u64::MAX), None);
        assert_eq!(
            opens.iter().collect::<Vec<_>>(),
            [Hears::Everything, Hears::App(ZOOM.to_owned())]
        );
    }

    #[test]
    fn a_probed_app_is_measured_and_its_tap_goes_on_as_the_recordings() {
        let mut whole = heard(0.0, 1.0, 0.5);
        whole.extend(heard(1.0, 1.0, 0.0));
        let mut whole = Some(whole);
        let gate = AudioGate::new(listen(Hears::Everything, Some(ZOOM)), false);
        let (capture, mut recording) = SystemAudioCapture::spawn_from(
            gate.clone(),
            move |hears, _| {
                assert_eq!(*hears, Hears::Everything, "the probe's tap goes on");
                Ok(Some(SystemAudio::scripted(whole.take().unwrap())))
            },
            |app, _| {
                assert_eq!(app, ZOOM);
                Ok(Some(SystemAudio::scripted(heard(1.5, 1.0, 0.25))))
            },
        )
        .unwrap();
        let length = capture.length();
        wait_until(|| gate.sound().of(ZOOM) == Duration::from_secs(1));
        wait_until(|| length.get() == Duration::from_secs(2));
        assert_eq!(gate.sound().recorded, Duration::from_secs(1));

        gate.set(
            listen(Hears::App(ZOOM.to_owned()), None),
            Microphone::Closed,
            false,
        );
        wait_until(|| gate.sound().probed.is_none());

        capture.stopper().stop();
        capture.finish().unwrap();
        recording.fill().unwrap();
        assert!(
            recording.samples().iter().all(|&sample| sample != 0.25),
            "what the probe measured before is not recorded"
        );
    }

    #[test]
    fn a_probe_that_is_slow_to_open_holds_nothing_up() {
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let mut taps = vec![heard(0.0, 1.0, 0.5), heard(1.0, 1.0, 0.25)].into_iter();
        let gate = AudioGate::new(listen(Hears::Everything, Some(ZOOM)), false);
        let (capture, _recording) = SystemAudioCapture::spawn_from(
            gate.clone(),
            move |_, _| Ok(Some(SystemAudio::scripted(taps.next().unwrap()))),
            move |_, _| {
                let _ = released.lock().unwrap().recv();
                Err(lost())
            },
        )
        .unwrap();
        let length = capture.length();
        wait_until(|| length.get() == Duration::from_secs(1));
        assert_eq!(gate.sound().probed, None);

        gate.set(
            listen(Hears::App(ZOOM.to_owned()), None),
            Microphone::Closed,
            false,
        );
        wait_until(|| length.get() == Duration::from_secs(2));

        capture.stopper().stop();
        capture.finish().unwrap();
        drop(release);
    }

    #[test]
    fn a_probe_that_fails_is_opened_again() {
        let opens = Arc::new(AtomicUsize::new(0));
        let gate = AudioGate::new(listen(Hears::Everything, Some(ZOOM)), false);
        let (capture, _recording) = SystemAudioCapture::spawn_from(
            gate.clone(),
            |_, _| Ok(Some(SystemAudio::scripted(heard(0.0, 1.0, 0.5)))),
            move |_, _| match opens.fetch_add(1, Ordering::Relaxed) {
                0 => Err(lost()),
                1 => {
                    let mut dies = heard(0.0, 0.5, 0.5);
                    dies.push(Err(lost()));
                    Ok(Some(SystemAudio::scripted(dies)))
                }
                _ => Ok(Some(SystemAudio::scripted(heard(0.0, 1.0, 0.5)))),
            },
        )
        .unwrap();

        wait_until(|| gate.sound().of(ZOOM) == Duration::from_secs(1));

        capture.stopper().stop();
        capture.finish().unwrap();
    }

    #[test]
    fn a_tap_that_takes_over_repeats_nothing_the_last_one_recorded() {
        let mut taps = vec![heard(0.0, 1.0, 0.5), heard(0.5, 1.5, 0.25)].into_iter();
        let gate = open_gate(Hears::Everything);
        let (capture, mut recording) = spawn(&gate, move |_| {
            Ok(SystemAudio::scripted(taps.next().unwrap()))
        });
        let length = capture.length();
        wait_until(|| length.get() == Duration::from_secs(1));

        gate.set(
            listen(Hears::App(ZOOM.to_owned()), None),
            Microphone::Closed,
            false,
        );
        wait_until(|| length.get() == Duration::from_secs(2));

        capture.stopper().stop();
        capture.finish().unwrap();
        recording.fill().unwrap();
        let samples = recording.samples();
        assert_eq!(samples.len(), 2 * SECOND);
        assert!(samples[..SECOND].iter().all(|&sample| sample == 0.5));
        assert!(samples[SECOND..].iter().all(|&sample| sample == 0.25));
    }

    #[test]
    fn a_stop_or_a_pause_while_a_lost_tap_opens_fails_nothing() {
        for is_pause in [false, true] {
            let gate = open_gate(Hears::Everything);
            gate.set(gate.listen(), Microphone::Open, false);
            let turned = gate.clone();
            let stopper = Arc::new(OnceLock::<Stopper>::new());
            let stops = Arc::clone(&stopper);
            let mut first = heard_now(1.0, 0.5);
            first.push(Err(lost()));
            let mut first = Some(first);
            let (capture, mut recording) = spawn(&gate, move |_| {
                if let Some(first) = first.take() {
                    return Ok(SystemAudio::scripted(first));
                }
                turned.set(None, Microphone::Closed, false);
                if !is_pause {
                    stops.wait().stop();
                }
                Err(system_audio::Error::PermissionDenied)
            });
            let (length, clock) = (capture.length(), capture.clock());
            wait_until(|| length.get() >= Duration::from_secs(1));
            stopper.get_or_init(|| capture.stopper());
            if is_pause {
                wait_until(|| capture.end().has_come() || clock.known_to() < Duration::MAX);
                capture.stopper().stop();
            }

            capture.finish().unwrap();
            recording.fill().unwrap();
            let samples = recording.samples();
            assert!(samples[..SECOND].iter().all(|&sample| sample == 0.5));
        }
    }

    #[test]
    fn a_sleep_closes_only_a_gate_that_asks_for_it_and_counts_as_paused() {
        let (awake, slept) = (Duration::from_secs(600), Duration::from_secs(720));
        assert_eq!(
            sleep_since(awake, awake + Duration::from_millis(90)),
            Duration::ZERO
        );
        assert_eq!(sleep_since(awake, slept), Duration::from_secs(120));
        for (closes, listens, after) in [(true, false, awake), (false, true, slept)] {
            let gate = AudioGate::new(listen(Hears::Everything, None), closes);
            let mut asleep = awake;
            gate.check_sleep(&mut asleep, awake + Duration::from_millis(90));
            assert!(gate.listen().is_some());

            asleep = awake;
            gate.check_sleep(&mut asleep, slept);

            assert_eq!(gate.listen().is_some(), listens);
            assert_eq!(asleep, after, "the pause counts from before the sleep");
        }
    }

    #[test]
    fn audio_lost_before_and_after_a_pause_keeps_its_place() {
        let mut first = heard_now(1.0, 0.5);
        first.push(Err(lost()));
        let mut taps = vec![Ok(first), Err(lost()), Err(lost()), Err(lost())].into_iter();
        let gate = open_gate(Hears::Everything);
        let paused = gate.clone();
        let mut opens = 0;
        let (capture, _recording) = spawn(&gate, move |_| {
            opens += 1;
            if opens == 2 {
                thread::sleep(REOPEN_INTERVAL);
                paused.set(None, Microphone::Closed, false);
            }
            taps.next()
                .unwrap_or_else(|| Ok(heard_now(1.0, 0.25)))
                .map(SystemAudio::scripted)
        });
        let length = capture.length();
        let mut at_pause = Duration::ZERO;
        wait_until(|| {
            let is_still = length.get() == std::mem::replace(&mut at_pause, length.get());
            thread::sleep(POLL_INTERVAL);
            is_still && at_pause >= Duration::from_secs(1) + REOPEN_INTERVAL + PAUSE_BREAK
        });

        gate.set(listen(Hears::Everything, None), Microphone::Closed, false);
        let lost_and_heard = Duration::from_secs(1) + REOPEN_INTERVAL;
        wait_until(|| length.get() >= at_pause + lost_and_heard);
        capture.stopper().stop();
        capture.finish().unwrap();
    }

    fn ended(
        open: impl FnMut(&Hears) -> Result<SystemAudio, system_audio::Error> + Send + 'static,
    ) -> Result<(), SystemTranscriptionError> {
        let (mut capture, _recording) = spawn(&open_gate(Hears::Everything), open);
        let worker = capture.worker.take().unwrap();
        worker.join().unwrap()
    }

    #[test]
    fn the_other_side_goes_on_at_once_after_a_pause_and_outlasts_a_lost_tap() {
        let gate = AudioGate::new(listen(Hears::Everything, None), true);
        let mut is_first = true;
        let (capture, _recording) = spawn(&gate, move |_| match std::mem::take(&mut is_first) {
            true => Ok(SystemAudio::scripted(heard_now(1.0, 0.5))),
            false => Err(system_audio::Error::PermissionDenied),
        });
        let (length, clock) = (capture.length(), capture.clock());
        wait_until(|| length.get() == Duration::from_secs(1));
        gate.set(None, Microphone::Paused, true);
        wait_until(|| clock.known_to() < Duration::MAX);

        gate.set(listen(Hears::Everything, None), Microphone::Open, true);
        wait_until(|| clock.known_to() == Duration::MAX);
        wait_until(|| gate.is_mac_audio_failing());
        assert!(!capture.end().has_come());

        gate.set(None, Microphone::Paused, true);
        wait_until(|| !gate.is_mac_audio_failing());

        gate.set(listen(Hears::Everything, None), Microphone::Closed, true);
        wait_until(|| capture.end().has_come());
        assert!(matches!(
            capture.finish(),
            Err(SystemTranscriptionError::PermissionDenied)
        ));
    }

    #[test]
    fn a_first_tap_that_fails_to_open_fails_the_capture() {
        assert!(matches!(
            ended(|_| Err(lost())),
            Err(SystemTranscriptionError::CaptureFailed { .. })
        ));
    }

    #[test]
    fn a_permission_taken_away_ends_the_capture_at_once() {
        let mut taps = vec![
            Err(system_audio::Error::PermissionDenied),
            Ok(SystemAudio::scripted([Err(lost())])),
        ];

        let result = ended(move |_| taps.pop().unwrap());

        assert!(matches!(
            result,
            Err(SystemTranscriptionError::PermissionDenied)
        ));
    }

    #[test]
    fn a_stop_while_the_tap_is_lost_keeps_what_was_heard() {
        let mut first = heard(0.0, 1.0, 0.5);
        first.push(Err(lost()));
        let mut first = Some(first);
        let (capture, mut recording) = spawn(&open_gate(Hears::Everything), move |_| {
            first.take().map(SystemAudio::scripted).ok_or_else(lost)
        });
        wait_until(|| recording.duration() >= Duration::from_secs(1));

        capture.stopper().stop();

        capture.finish().unwrap();
        recording.fill().unwrap();
        assert_eq!(recording.samples().len(), SECOND);
    }

    #[test]
    fn a_recording_goes_as_far_as_its_clock_while_no_audio_arrives() {
        let length = RecordedLength::default();
        length.set(10 * SECOND as u64);
        assert_eq!(length.recorded_to(), 10 * SECOND as u64);

        let start = power::time_awake().saturating_sub(Duration::from_secs(20));
        length.0.clock.start(start, 0);
        let recorded_to = length.recorded_to();
        assert!((20..25).contains(&(recorded_to / SECOND as u64)));

        length.0.clock.stop(recorded_to);
        assert_eq!(length.recorded_to(), 10 * SECOND as u64, "paused");
    }

    #[test]
    fn a_recording_that_ends_without_its_tap_says_how_much_it_missed() {
        let (_recording, writer) = Recording::open();
        let gaps = Gaps::default();
        let mut recording = AlignedRecording::new(writer, gaps.clone(), RecordedLength::default());

        recording.begin_loss(Duration::ZERO);
        recording.end_loss(Duration::from_secs(20));

        let missed = gaps.next_through(u64::MAX).unwrap();
        assert_eq!((missed.at, missed.lasted.as_secs()), (0, 20));
        assert_eq!(gaps.next_through(u64::MAX), None);
    }

    #[test]
    fn a_stop_before_the_tap_opens_records_nothing() {
        let (mut recording, writer) = Recording::open();
        let stop = Stopper::new();
        stop.stop();

        record(
            |_| panic!("a stopped capture opens no tap"),
            Probe::new(no_probe),
            AlignedRecording::new(writer, Gaps::default(), RecordedLength::default()),
            &open_gate(Hears::Everything),
            &stop,
        )
        .unwrap();

        recording.fill().unwrap();
        assert!(recording.samples().is_empty());
    }

    #[test]
    fn spawn_returns_while_native_startup_is_pending() {
        let (release, pending) = mpsc::channel();
        let (returned, result) = mpsc::channel();
        let caller = thread::spawn(move || {
            let tap = SystemAudioCapture::spawn_with(move |capture, stop| {
                pending.recv().unwrap();
                assert!(stop.is_stopped());
                capture.finish();
                Ok(())
            });
            returned.send(tap).unwrap();
        });
        let early = result.recv_timeout(Duration::from_secs(1));
        if let Ok(Ok((tap, _))) = &early {
            tap.stopper().stop();
        }
        release.send(()).unwrap();
        caller.join().unwrap();
        let returned_before_ready = early.is_ok();
        let (tap, _) = early.unwrap_or_else(|_| result.recv().unwrap()).unwrap();
        tap.finish().unwrap();
        assert!(returned_before_ready, "spawn waited for native startup");
    }

    #[test]
    fn finish_preserves_a_native_startup_failure() {
        let before = power::time_awake();
        let (tap, mut recording) =
            SystemAudioCapture::spawn_with(|_, _| Err(SystemTranscriptionError::PermissionDenied))
                .unwrap();
        let end = tap.end();
        end.wait();
        let failed = end.stopped_at().unwrap();
        assert!((before..=power::time_awake()).contains(&failed));
        assert!(matches!(
            tap.finish(),
            Err(SystemTranscriptionError::PermissionDenied)
        ));
        assert_eq!(end.stopped_at(), Some(failed));
        assert!(recording.fill().is_err());
    }

    #[cfg(target_os = "macos")]
    mod native {
        use std::process::Command;

        use aria_primitives::process::{ChildProcess, WaitOutcome};
        use cidre::core_audio as ca;

        use super::*;

        fn loudest_during(play: impl FnOnce()) -> f32 {
            let (tap, mut recording) =
                SystemAudioCapture::spawn(open_gate(Hears::Everything)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while recording.duration().is_zero() {
                assert!(
                    recording.ended_at().is_none(),
                    "capture ended during startup"
                );
                assert!(Instant::now() < deadline, "capture did not produce samples");
                thread::sleep(POLL_INTERVAL);
            }
            play();
            tap.stopper().stop();
            tap.finish().unwrap();
            recording.fill().unwrap();
            recording
                .samples()
                .iter()
                .fold(0.0, |loudest, sample| sample.abs().max(loudest))
        }

        fn run(program: &str, arguments: &[&str]) {
            let mut command = Command::new(program);
            command.args(arguments);
            let mut child = ChildProcess::spawn(&mut command).unwrap();
            assert!(matches!(
                child.wait_until(Instant::now() + Duration::from_secs(10), || false),
                Ok(WaitOutcome::Exited(status)) if status.success()
            ));
        }

        #[test]
        #[ignore = "captures system audio and plays a quiet test sound"]
        fn capture_hears_another_app_and_releases_its_resources() {
            fn resources() -> (usize, usize) {
                (
                    ca::System::taps().unwrap().len(),
                    ca::System::devices().unwrap().len(),
                )
            }

            let before = resources();
            for _ in 0..3 {
                let loudest = loudest_during(|| {
                    // The shell exits first, so the player isn't Aria's child.
                    // `set -m` gives it a group of its own, which outlives the
                    // shell's.
                    run(
                        "/bin/sh",
                        &[
                            "-c",
                            "set -m; /usr/bin/afplay -v 0.05 /System/Library/Sounds/Glass.aiff >/dev/null 2>&1 &",
                        ],
                    );
                    thread::sleep(Duration::from_secs(2));
                });
                assert!(loudest > 0.001, "the sound was not heard");
                let deadline = Instant::now() + Duration::from_secs(2);
                while resources() != before {
                    assert!(Instant::now() < deadline, "native resources remain");
                    thread::sleep(POLL_INTERVAL);
                }
            }
        }

        #[test]
        #[ignore = "captures system audio and plays quiet test sounds; needs every other app silent"]
        fn capture_leaves_out_the_programs_aria_plays_sounds_with() {
            for _ in 0..3 {
                let chime = loudest_during(|| {
                    run(
                        "/usr/bin/afplay",
                        &["-v", "0.1", "/System/Library/Sounds/Glass.aiff"],
                    );
                });
                let speech = loudest_during(|| run("/usr/bin/say", &["[[volm 0.15]] hello there"]));
                assert_eq!((chime, speech), (0.0, 0.0));
            }
        }
    }
}
