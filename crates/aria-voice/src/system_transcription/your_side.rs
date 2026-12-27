//! Carries the microphone into a recording of its own, on the session's clock.
//!
//! Only what the session may keep is written: while the microphone was open,
//! outside every reserved range, and while the session's clock ran. Silence
//! stands in for the rest, so both sides stay aligned.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use aria_kit::audio::{
    CANONICAL_SAMPLE_RATE, CaptureError, InputDeviceId, Recording, RecordingReader,
    RecordingWriter, Resampler, TimedMicrophone, canonical_duration, canonical_samples,
    f32_from_pcm16, pcm16_from_f32,
};
use aria_platform::power;
use aria_primitives::error_chain;
use aria_primitives::thread::raise_scheduling_class;

use super::clock::{Placed, SessionClock};
use super::openings::Openings;
use super::reserved::{REMOTE_REACH, ReservedAudio, Settled};
use super::tap::{
    AudioGate, CaptureEnd, FAILING_AFTER, Gap, GapKind, Gaps, NOTICED_GAP, SystemAudioCapture,
    lasting, silence,
};
use crate::level::{Scale, level_of};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const REOPEN_INTERVAL: Duration = Duration::from_millis(500);
const FOLLOW_EVERY: Duration = Duration::from_secs(1);
/// A microphone that delivers nothing for this long is opened again.
const STALLED_AFTER: Duration = Duration::from_secs(10);
/// How far audio may start from where the last one ended and still join it. A
/// clock is never exact.
const SLACK: Duration = Duration::from_millis(20);
/// How much audio waits in memory until Aria knows whether it may keep it. A
/// browser call can be silent for long while someone presents.
pub(super) const MAX_WAITING: Duration = Duration::from_secs(10 * 60);
/// About 60 MB, which holds all of that at 48 kHz. A microphone can run at
/// eight times the rate.
const MAX_WAITING_SAMPLES: usize = 10 * 60 * 48_000;
const LEVELS_A_SECOND: u32 = 20;

pub struct YourRecording {
    pub(super) reader: RecordingReader,
    pub(super) gaps: Gaps,
}

impl YourRecording {
    pub fn fork(&self) -> Self {
        Self {
            reader: self.reader.fork(),
            gaps: self.gaps.clone(),
        }
    }
}

/// Each is called on the capture's own thread.
pub struct YourSideEvents<R, E, L> {
    /// The recording began.
    pub recorded: R,
    /// This part of the recording must be deleted from every copy.
    pub erased: E,
    /// How loud the microphone is, from 0 to 1.
    pub level: L,
}

pub struct YourSideCapture {
    erases: Arc<AtomicBool>,
    /// Hangs up once the recording is over.
    recorded: mpsc::Receiver<()>,
}

#[derive(Clone)]
pub struct YourSideEraser(Arc<AtomicBool>);

impl YourSideEraser {
    pub fn erase(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Clone, Default)]
pub struct Erased(Arc<Mutex<Vec<Range<u64>>>>);

impl Erased {
    pub fn push(&self, range: Range<u64>) {
        self.lock().push(range);
    }

    pub(super) fn all(&self) -> Vec<Range<u64>> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Range<u64>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl YourSideCapture {
    /// Runs beside `capture`, and ends once that has ended and nothing more can
    /// be reserved in its audio. `wanted` names the microphone to use.
    pub fn spawn<R, E, L>(
        capture: &SystemAudioCapture,
        gate: AudioGate,
        reserved: ReservedAudio,
        wanted: impl Fn() -> Option<InputDeviceId> + Send + 'static,
        events: YourSideEvents<R, E, L>,
    ) -> std::io::Result<Self>
    where
        R: Fn(YourRecording) + Send + 'static,
        E: Fn(Range<u64>) + Send + 'static,
        L: Fn(f32) + Send + 'static,
    {
        Self::spawn_with(
            gate,
            reserved,
            capture.clock(),
            capture.end(),
            wanted,
            TimedMicrophone::open,
            events,
        )
    }

    fn spawn_with<O, R, E, L>(
        gate: AudioGate,
        reserved: ReservedAudio,
        clock: SessionClock,
        end: CaptureEnd,
        wanted: impl Fn() -> Option<InputDeviceId> + Send + 'static,
        open: O,
        events: YourSideEvents<R, E, L>,
    ) -> std::io::Result<Self>
    where
        O: FnMut(Option<&InputDeviceId>) -> Result<TimedMicrophone, CaptureError> + Send + 'static,
        R: Fn(YourRecording) + Send + 'static,
        E: Fn(Range<u64>) + Send + 'static,
        L: Fn(f32) + Send + 'static,
    {
        let erases = Arc::new(AtomicBool::new(false));
        let erasing = Arc::clone(&erases);
        let (records, recorded) = mpsc::channel::<()>();
        thread::Builder::new()
            .name("aria-your-side".into())
            .spawn(move || {
                raise_scheduling_class();
                let mut device = Device::new(open);
                let mut kept = Kept::new(clock, events);
                kept.has_audio = gate.has_microphone_audio();
                let mut settled = Settled::default();
                loop {
                    let now = power::time_awake();
                    let step = match end.stopped_at() {
                        None => CaptureStep::Running(now),
                        Some(stop) if end.has_come() => CaptureStep::Ended(stop),
                        Some(_) => CaptureStep::Stopping,
                    };
                    let lost = device.lost.unwrap_or(Duration::MAX);
                    let (openings, stable_through) =
                        gate.openings_since(kept.undecided_from().min(lost));
                    device.keep(openings.is_open(), &wanted, &mut kept, now, || {
                        end.stopped_at()
                    });
                    gate.set_microphone_failing(device.is_failing(now));
                    if erasing.swap(false, Ordering::AcqRel) {
                        kept.erase_all();
                    }
                    let from = openings
                        .open_in((kept.settled_to, Duration::MAX))
                        .next()
                        .map_or(Duration::MAX, |(from, _)| from);
                    settled.refresh(&reserved, from);
                    let done = kept.advance(step, stable_through, &settled, &openings);
                    gate.set_microphone_recorded(kept.has_audio);
                    if done {
                        break;
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                kept.end();
                drop(records);
                if let Some(to) = &kept.recorded_to {
                    // A remote dictation can still reach the last recorded sample.
                    let until = to.at + REMOTE_REACH;
                    loop {
                        let now = power::time_awake();
                        settled.refresh(&reserved, Duration::MAX);
                        kept.take_back(&settled);
                        if now >= until {
                            break;
                        }
                        thread::sleep((until - now).min(REOPEN_INTERVAL));
                    }
                }
            })?;
        Ok(Self { erases, recorded })
    }

    pub fn eraser(&self) -> YourSideEraser {
        YourSideEraser(Arc::clone(&self.erases))
    }
}

/// Blocks until the recording is over, so the session's capture must have
/// ended.
impl Drop for YourSideCapture {
    fn drop(&mut self) {
        let _ = self.recorded.recv();
    }
}

struct Device<O> {
    open: O,
    microphone: Option<TimedMicrophone>,
    /// Since when it is wanted and gone.
    lost: Option<Duration>,
    /// Up to when it was heard. `None` if nothing was heard since it is wanted.
    heard_to: Option<Duration>,
    opened_at: Duration,
    retry_at: Duration,
    follow_at: Duration,
}

impl<O> Device<O>
where
    O: FnMut(Option<&InputDeviceId>) -> Result<TimedMicrophone, CaptureError>,
{
    fn new(open: O) -> Self {
        Self {
            open,
            microphone: None,
            lost: None,
            heard_to: None,
            opened_at: Duration::ZERO,
            retry_at: Duration::ZERO,
            follow_at: Duration::ZERO,
        }
    }

    /// Hears the microphone while `is_open`. The fallback is used when `wanted`
    /// names none.
    fn keep<R, E, L>(
        &mut self,
        is_open: bool,
        wanted: &impl Fn() -> Option<InputDeviceId>,
        kept: &mut Kept<R, E, L>,
        now: Duration,
        stopped_at: impl Fn() -> Option<Duration>,
    ) where
        R: Fn(YourRecording),
        E: Fn(Range<u64>),
        L: Fn(f32),
    {
        let stop = stopped_at();
        if !is_open || stop.is_some() {
            if stop.is_some()
                && let Err(error) = self.read(kept, stopped_at)
            {
                tracing::debug!(error = %error_chain(&error), "the microphone was lost at Stop");
            }
            self.microphone = None;
            let was_heard = self.heard_to.take().is_some();
            if let Some(lost) = self.lost.take().filter(|_| was_heard) {
                kept.missed.push((lost, stop.unwrap_or(now)));
            }
            return;
        }
        if let Some(microphone) = &self.microphone
            && now >= self.follow_at
        {
            self.follow_at = now + FOLLOW_EVERY;
            if !microphone.follows(wanted().as_ref()) {
                tracing::info!("another microphone is used for this session now");
                self.microphone = None;
                self.retry_at = now;
            }
        }
        let last_sign = self
            .heard_to
            .map_or(self.opened_at, |at| at.max(self.opened_at));
        if self.microphone.is_some() && now.saturating_sub(last_sign) >= STALLED_AFTER {
            tracing::warn!("the microphone delivers nothing; opening it again");
            self.microphone = None;
        }
        if self.microphone.is_none() {
            // Its last audio ended before anyone noticed.
            self.lost.get_or_insert(self.heard_to.unwrap_or(now));
            if now < self.retry_at {
                return;
            }
            self.retry_at = now + REOPEN_INTERVAL;
            let input = wanted();
            if stopped_at().is_some() {
                return;
            }
            match (self.open)(input.as_ref()) {
                Ok(microphone) => {
                    self.microphone = Some(microphone);
                    self.opened_at = now;
                }
                Err(error) => {
                    tracing::debug!(error = %error_chain(&error), "the microphone can't be opened for a session");
                    return;
                }
            }
        }
        if let Err(error) = self.read(kept, &stopped_at) {
            tracing::warn!(error = %error_chain(&error), "the microphone was lost; opening it again");
            self.microphone = None;
        }
        if stopped_at().is_some() {
            self.microphone = None;
        }
    }

    fn read<R, E, L>(
        &mut self,
        kept: &mut Kept<R, E, L>,
        stopped_at: impl Fn() -> Option<Duration>,
    ) -> Result<(), CaptureError>
    where
        R: Fn(YourRecording),
        E: Fn(Range<u64>),
        L: Fn(f32),
    {
        let Some(microphone) = &mut self.microphone else {
            return Ok(());
        };
        let mut samples = [0.0; 1_024];
        let rate = microphone.sample_rate();
        while let Some(heard) = microphone.read(&mut samples)? {
            let count = stopped_at().map_or(heard.samples, |stop| {
                sample_index(stop.saturating_sub(heard.at), rate).min(heard.samples)
            });
            if count == 0 {
                break;
            }
            if let Some(lost) = self.lost.take()
                && self.heard_to.is_some()
            {
                kept.missed.push((lost, heard.at));
            }
            self.heard_to = Some(heard.at + lasting(count, rate));
            kept.hear(heard.at, rate, &samples[..count]);
            if count < heard.samples {
                break;
            }
        }
        Ok(())
    }

    fn is_failing(&self, now: Duration) -> bool {
        self.lost
            .is_some_and(|lost| now.saturating_sub(lost) >= FAILING_AFTER)
    }
}

enum CaptureStep {
    Running(Duration),
    Stopping,
    Ended(Duration),
}

struct RecordedEnd {
    at: Duration,
    position: u64,
}

struct Kept<R, E, L> {
    clock: SessionClock,
    /// `None` once the recording is over, so nobody waits for another.
    recorded: Option<R>,
    erased: E,
    level: L,
    waiting: VecDeque<Block>,
    waits: Duration,
    waiting_samples: usize,
    measured: Vec<f32>,
    /// Host times the microphone was gone while it was wanted.
    missed: Vec<(Duration, Duration)>,
    /// Everything before is written, or never will be.
    settled_to: Duration,
    last_reserved: u64,
    recording: Option<Writing>,
    recorded_to: Option<RecordedEnd>,
    /// Whether anything was recorded that the person can still take back.
    has_audio: bool,
}

struct Block {
    from: Duration,
    sample_rate: u32,
    samples: Vec<i16>,
}

fn sample_index(into: Duration, rate: u32) -> usize {
    (into.as_secs_f64() * f64::from(rate)).round() as usize
}

impl Block {
    fn lasted(&self) -> Duration {
        lasting(self.samples.len(), self.sample_rate)
    }

    fn to(&self) -> Duration {
        self.from + self.lasted()
    }

    fn part(&self, from: Duration, to: Duration) -> Vec<f32> {
        let index = |at: Duration| {
            sample_index(at.saturating_sub(self.from), self.sample_rate).min(self.samples.len())
        };
        let part = &self.samples[index(from)..index(to)];
        part.iter().copied().map(f32_from_pcm16).collect()
    }
}

impl<R, E, L> Kept<R, E, L>
where
    R: Fn(YourRecording),
    E: Fn(Range<u64>),
    L: Fn(f32),
{
    fn new(clock: SessionClock, events: YourSideEvents<R, E, L>) -> Self {
        let YourSideEvents {
            recorded,
            erased,
            level,
        } = events;
        Self {
            clock,
            recorded: Some(recorded),
            erased,
            level,
            waiting: VecDeque::new(),
            waits: Duration::ZERO,
            waiting_samples: 0,
            measured: Vec::new(),
            missed: Vec::new(),
            settled_to: Duration::ZERO,
            last_reserved: 0,
            recording: None,
            recorded_to: None,
            has_audio: false,
        }
    }

    /// Nobody asks again whether anything before this was allowed.
    fn undecided_from(&self) -> Duration {
        let waiting = self.waiting.front().map(|block| block.from);
        let missed = self.missed.iter().map(|&(from, _)| from);
        waiting
            .into_iter()
            .chain(missed)
            .fold(self.settled_to, Duration::min)
    }

    fn hear(&mut self, from: Duration, sample_rate: u32, samples: &[f32]) {
        self.measured.extend_from_slice(samples);
        if self.measured.len() >= (sample_rate / LEVELS_A_SECOND) as usize {
            (self.level)(level_of(&self.measured, Scale::Microphone));
            self.measured.clear();
        }
        let block = Block {
            from,
            sample_rate,
            samples: samples.iter().copied().map(pcm16_from_f32).collect(),
        };
        self.waits += block.lasted();
        self.waiting_samples += block.samples.len();
        self.waiting.push_back(block);
        while (self.waits > MAX_WAITING || self.waiting_samples > MAX_WAITING_SAMPLES)
            && let Some(dropped) = self.next_waiting()
        {
            match self.missed.last_mut() {
                Some((from, to)) if *from <= dropped.from && *to + SLACK > dropped.from => {
                    *to = dropped.to();
                }
                _ => self.missed.push((dropped.from, dropped.to())),
            }
        }
    }

    fn next_waiting(&mut self) -> Option<Block> {
        let block = self.waiting.pop_front()?;
        self.waits = self.waits.saturating_sub(block.lasted());
        self.waiting_samples -= block.samples.len();
        Some(block)
    }

    fn put_back(&mut self, block: Block) {
        self.waits += block.lasted();
        self.waiting_samples += block.samples.len();
        self.waiting.push_front(block);
    }

    fn advance(
        &mut self,
        step: CaptureStep,
        stable_through: Duration,
        settled: &Settled,
        openings: &Openings,
    ) -> bool {
        match step {
            CaptureStep::Running(now) => {
                let through = settled.to.min(openings.decided_to(now)).min(stable_through);
                self.settle(through, settled, |span| openings.open_in(span));
                false
            }
            CaptureStep::Stopping => {
                // The tap can still place waiting audio, but the disk can already
                // save earlier audio that a phone just reserved.
                self.take_back(settled);
                self.recording.is_none() && self.waiting.is_empty()
            }
            CaptureStep::Ended(stop) => self.drain(stop.min(stable_through), settled, openings),
        }
    }

    fn drain(&mut self, stop: Duration, settled: &Settled, openings: &Openings) -> bool {
        let to = stop
            .min(openings.decided_to(stop))
            .min(self.clock.known_to());
        let done = settled.to >= to
            || self.waiting.front().is_none_or(|block| block.from >= to)
            || openings.open_in((settled.to, to)).next().is_none();
        if done {
            for (_, end) in &mut self.missed {
                *end = (*end).min(to);
            }
        }
        self.settle(if done { to } else { settled.to }, settled, |span| {
            openings.open_in(span)
        });
        done
    }

    /// Writes what was heard before `through`, where `open` allows it and
    /// nothing reserves it.
    fn settle<I: IntoIterator<Item = (Duration, Duration)>>(
        &mut self,
        through: Duration,
        settled: &Settled,
        open: impl Fn((Duration, Duration)) -> I,
    ) {
        self.take_back(settled);
        // While the clock stands still, later audio waits, because it may still
        // get a place.
        let through = through.min(self.clock.known_to());
        if through <= self.settled_to {
            self.note_missed(through, &open);
            return;
        }
        while let Some(block) = self.next_waiting() {
            if block.from >= through {
                self.put_back(block);
                break;
            }
            let to = block.to();
            for (from, to) in open((block.from.max(self.settled_to), to.min(through))) {
                for free in settled.free((from, to)) {
                    for placed in self.clock.placed(free) {
                        self.write(&block, placed);
                    }
                }
            }
            if to > through {
                self.put_back(block);
                break;
            }
        }
        self.note_missed(through, &open);
        if let Some(recording) = &mut self.recording
            && let Some(place) = self
                .clock
                .placed((self.settled_to, through))
                .last()
                .filter(|placed| placed.to == through)
        {
            recording.go_on_to(place.position + canonical_samples(place.to - place.from));
        }
        self.settled_to = through;
    }

    fn write(&mut self, block: &Block, placed: Placed) {
        let samples = block.part(placed.from, placed.to);
        if samples.is_empty() {
            return;
        }
        let recording = match &mut self.recording {
            Some(recording) => recording,
            None => {
                let (reader, writer) = Recording::open_at(placed.position as usize);
                let gaps = Gaps::default();
                if let Some(recorded) = &self.recorded {
                    recorded(YourRecording {
                        reader,
                        gaps: gaps.clone(),
                    });
                }
                self.recording
                    .insert(Writing::new(writer, placed.position, gaps))
            }
        };
        if let Some(position) = recording.push(placed.position, block.sample_rate, &samples) {
            let at = self
                .recorded_to
                .as_ref()
                .map_or(placed.to, |last| last.at.max(placed.to));
            self.recorded_to = Some(RecordedEnd { at, position });
            self.has_audio = true;
        }
    }

    fn note_missed<I: IntoIterator<Item = (Duration, Duration)>>(
        &mut self,
        through: Duration,
        open: &impl Fn((Duration, Duration)) -> I,
    ) {
        let Some(recording) = &self.recording else {
            return;
        };
        let clock = &self.clock;
        self.missed.retain(|&(from, to)| {
            if to > through {
                return true;
            }
            for span in open((from, to)) {
                for placed in clock.placed(span) {
                    let lasted = placed.to - placed.from;
                    if lasted >= NOTICED_GAP {
                        recording.gaps.push(Gap {
                            at: placed.position,
                            lasted,
                            kind: GapKind::Missing,
                        });
                    }
                }
            }
            false
        });
    }

    /// Erases what was written before its reservation was known, as for a
    /// dictation from an iPhone.
    fn take_back(&mut self, settled: &Settled) {
        let new = settled.after(self.last_reserved);
        if let Some(last) = new.last() {
            self.last_reserved = last.id;
        }
        if let Some(last) = &self.recorded_to {
            for range in new {
                let end = range.to.map_or(last.at, |to| to.min(last.at));
                if range.from >= end {
                    continue;
                }
                for placed in self.clock.placed((range.from, end)) {
                    // Joined blocks can run ahead of host time. Include the
                    // resampler's tail, but not silence added after the loss.
                    let to = if placed.to == last.at {
                        last.position
                    } else {
                        (placed.position + canonical_samples(placed.to - placed.from))
                            .min(last.position)
                    };
                    if placed.position < to {
                        (self.erased)(placed.position..to);
                    }
                }
            }
        }
    }

    fn erase_all(&mut self) {
        self.waiting.clear();
        self.waits = Duration::ZERO;
        self.waiting_samples = 0;
        self.measured.clear();
        self.has_audio = false;
        self.recorded_to = None;
        self.missed.clear();
        if let Some(recording) = &mut self.recording {
            recording.end_span();
            (self.erased)(0..recording.written);
        }
    }

    fn end(&mut self) {
        self.recorded = None;
        self.waiting = VecDeque::new();
        self.measured = Vec::new();
        self.missed = Vec::new();
        if let Some(mut recording) = self.recording.take() {
            recording.end_span();
            recording.writer.finish();
        }
    }
}

struct Writing {
    writer: RecordingWriter,
    written: u64,
    gaps: Gaps,
    span: Option<OpenSpan>,
}

struct OpenSpan {
    resampler: Resampler,
    sample_rate: u32,
    from: u64,
    heard: usize,
}

impl OpenSpan {
    fn place(&self) -> u64 {
        let samples = self.heard as u128 * u128::from(CANONICAL_SAMPLE_RATE);
        self.from + (samples / u128::from(self.sample_rate)) as u64
    }
}

impl Writing {
    fn new(writer: RecordingWriter, written: u64, gaps: Gaps) -> Self {
        Self {
            writer,
            written,
            gaps,
            span: None,
        }
    }

    fn push(&mut self, position: u64, sample_rate: u32, mut samples: &[f32]) -> Option<u64> {
        let goes_on = self.span.as_ref().is_some_and(|span| {
            span.sample_rate == sample_rate
                && span.place().abs_diff(position) < canonical_samples(SLACK)
        });
        if !goes_on {
            self.end_span();
            self.write_silence_to(position);
            // A device clock that runs fast gets ahead of the session's.
            let ahead = canonical_duration(self.written.saturating_sub(position));
            let extra = (ahead.as_secs_f64() * f64::from(sample_rate)).round() as usize;
            samples = &samples[extra.min(samples.len())..];
            if samples.is_empty() {
                return None;
            }
            match Resampler::new(sample_rate) {
                Ok(resampler) => {
                    self.span = Some(OpenSpan {
                        resampler,
                        sample_rate,
                        from: self.written,
                        heard: 0,
                    });
                }
                Err(error) => {
                    tracing::warn!(error = %error_chain(&error), "the microphone's sample rate can't be used");
                    return None;
                }
            }
        }
        let span = self.span.as_mut()?;
        let before = self.written;
        let (writer, written) = (&mut self.writer, &mut self.written);
        let pushed = span.resampler.push(samples, |block| {
            writer.push(block);
            *written += block.len() as u64;
        });
        span.heard += samples.len();
        if let Err(error) = pushed {
            tracing::warn!(error = %error_chain(&error), "some of the microphone's audio is lost");
            self.span = None;
            return (self.written > before).then_some(self.written);
        }
        let to = span.place();
        (to > span.from).then_some(to)
    }

    /// Fills up to `position` with silence, unless the last audio already
    /// reaches it.
    fn go_on_to(&mut self, position: u64) {
        if self
            .span
            .as_ref()
            .is_some_and(|span| span.place() + canonical_samples(SLACK) > position)
        {
            return;
        }
        self.end_span();
        self.write_silence_to(position);
    }

    fn write_silence_to(&mut self, position: u64) {
        for block in silence(position.saturating_sub(self.written)) {
            self.writer.push(block);
            self.written += block.len() as u64;
        }
    }

    fn end_span(&mut self) {
        let Some(span) = self.span.take() else {
            return;
        };
        let (writer, written) = (&mut self.writer, &mut self.written);
        let ended = span.resampler.finish(|block| {
            writer.push(block);
            *written += block.len() as u64;
        });
        if let Err(error) = ended {
            tracing::warn!(error = %error_chain(&error), "some of the microphone's audio is lost");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::openings::Microphone;
    use super::super::reserved::Reserved;
    use super::super::tap::{Hears, Listen};
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// The session's clock started at second 10 of the host's.
    fn clock() -> SessionClock {
        let clock = SessionClock::default();
        clock.start(10 * SECOND, 0);
        clock
    }

    struct Heard {
        recordings: mpsc::Receiver<YourRecording>,
        erased: Erased,
    }

    impl Heard {
        /// The level of each second in the recording, from second 0 of the
        /// session on. `None` before it begins.
        fn seconds(&self) -> Vec<Option<i32>> {
            let Ok(YourRecording { mut reader, .. }) = self.recordings.try_recv() else {
                return Vec::new();
            };
            reader.fill().expect("the recording ends well");
            let from = reader.held_from() / u64::from(CANONICAL_SAMPLE_RATE);
            let levels = reader
                .samples()
                .chunks(CANONICAL_SAMPLE_RATE as usize)
                .map(|second| Some((second[second.len() / 2] * 100.0).round() as i32));
            std::iter::repeat_n(None, from as usize)
                .chain(levels)
                .collect()
        }
    }

    #[allow(clippy::type_complexity, reason = "closures have no names")]
    fn kept(
        clock: SessionClock,
    ) -> (
        Kept<impl Fn(YourRecording), impl Fn(Range<u64>), impl Fn(f32)>,
        Heard,
    ) {
        let (send, recordings) = mpsc::channel();
        let erased = Erased::default();
        let erasing = erased.clone();
        let events = YourSideEvents {
            recorded: move |recording| {
                let _ = send.send(recording);
            },
            erased: move |range| erasing.push(range),
            level: |_| {},
        };
        (Kept::new(clock, events), Heard { recordings, erased })
    }

    fn hear<R, E, L>(kept: &mut Kept<R, E, L>, seconds: Range<u32>)
    where
        R: Fn(YourRecording),
        E: Fn(Range<u64>),
        L: Fn(f32),
    {
        for second in seconds {
            let samples = vec![second as f32 / 100.0; CANONICAL_SAMPLE_RATE as usize];
            kept.hear(second * SECOND, CANONICAL_SAMPLE_RATE, &samples);
        }
    }

    fn reserved(ranges: &[(u64, u32, u32)]) -> Settled {
        Settled::with_ranges(ranges.iter().map(|&(id, from, to)| Reserved {
            id,
            from: from * SECOND,
            to: Some(to * SECOND),
        }))
    }

    fn phone(at: Duration) -> Settled {
        let mut settled = Settled::with_ranges([Reserved {
            id: 1,
            from: at - REMOTE_REACH,
            to: None,
        }]);
        settled.to = at - aria_kit::audio::Microphone::REACH;
        settled
    }

    fn everything(span: (Duration, Duration)) -> Vec<(Duration, Duration)> {
        vec![span]
    }

    #[test]
    fn only_what_the_session_may_keep_is_recorded_and_at_its_place() {
        let clock = clock();
        clock.stop(canonical_samples(8 * SECOND));
        clock.start(20 * SECOND, canonical_samples(9 * SECOND));
        let (mut kept, heard) = kept(clock);
        let mut openings = Openings::default();
        openings.turn(12 * SECOND, Microphone::Open);
        openings.turn(17 * SECOND, Microphone::Closed);
        openings.turn(20 * SECOND, Microphone::Open);
        let open = |span| openings.open_in(span).collect::<Vec<_>>();

        hear(&mut kept, 8..23);
        for through in 9..=23 {
            kept.settle(through * SECOND, &reserved(&[(1, 14, 16)]), open);
        }
        kept.end();

        let silent = Some(0);
        assert_eq!(
            heard.seconds(),
            [
                None,
                None,
                Some(12),
                Some(13),
                silent, // Reserved.
                silent,
                Some(16),
                silent, // Closed.
                silent, // The clock stood still.
                Some(20),
                Some(21),
                Some(22),
            ]
        );
    }

    #[test]
    fn what_waits_is_written_only_once_it_is_settled() {
        let (mut kept, heard) = kept(clock());
        hear(&mut kept, 10..14);
        kept.settle(12 * SECOND, &reserved(&[]), everything);
        kept.settle(14 * SECOND, &reserved(&[(1, 12, 20)]), everything);
        kept.end();
        assert_eq!(heard.seconds()[..2], [Some(10), Some(11)]);
        assert!(heard.seconds().iter().all(|level| *level != Some(12)));
        assert_eq!(heard.erased.all(), []);
    }

    #[test]
    fn a_dictation_from_a_phone_takes_back_what_is_already_written() {
        let (mut kept, heard) = kept(clock());
        hear(&mut kept, 10..20);
        kept.settle(18 * SECOND, &reserved(&[]), everything);
        kept.settle(18 * SECOND, &reserved(&[(1, 15, 25)]), everything);
        kept.settle(20 * SECOND, &reserved(&[(1, 15, 25)]), everything);
        let erased = canonical_samples(5 * SECOND)..canonical_samples(8 * SECOND);
        assert_eq!(heard.erased.all(), std::slice::from_ref(&erased));
        kept.end();
        let seconds = heard.seconds();
        assert_eq!(seconds[8..], [Some(0), Some(0)]);
    }

    #[test]
    fn erasing_takes_what_is_written_and_what_waits() {
        let (mut kept, heard) = kept(clock());
        hear(&mut kept, 10..15);
        kept.settle(13 * SECOND, &reserved(&[]), everything);
        kept.erase_all();
        kept.settle(15 * SECOND, &reserved(&[]), everything);
        hear(&mut kept, 15..16);
        kept.settle(16 * SECOND, &reserved(&[]), everything);
        let erased = 0..canonical_samples(3 * SECOND);
        assert_eq!(heard.erased.all(), std::slice::from_ref(&erased));
        kept.end();
        assert_eq!(heard.seconds()[3..], [Some(0), Some(0), Some(15)]);
    }

    #[test]
    fn erasing_takes_the_marks_of_what_was_missing_too() {
        let (mut kept, heard) = kept(clock());
        hear(&mut kept, 10..12);
        kept.settle(12 * SECOND, &reserved(&[]), everything);
        kept.missed.push((12 * SECOND, 15 * SECOND));
        kept.erase_all();
        hear(&mut kept, 15..16);
        kept.settle(16 * SECOND, &reserved(&[]), everything);
        kept.end();
        let recording = heard.recordings.try_recv().expect("a recording");
        assert_eq!(recording.gaps.next_through(u64::MAX), None);
    }

    #[test]
    fn a_microphone_that_was_gone_leaves_a_mark() {
        let (mut kept, heard) = kept(clock());
        hear(&mut kept, 10..12);
        kept.missed.push((12 * SECOND, 15 * SECOND));
        kept.missed.push((15 * SECOND, 15 * SECOND + SECOND / 2));
        hear(&mut kept, 16..17);
        kept.settle(17 * SECOND, &reserved(&[]), everything);
        kept.end();
        let recording = heard.recordings.try_recv().expect("a recording");
        let gap = recording.gaps.next_through(u64::MAX).expect("a gap");
        assert_eq!(gap.at, canonical_samples(2 * SECOND));
        assert_eq!(gap.lasted, 3 * SECOND);
        assert_eq!(recording.gaps.next_through(u64::MAX), None);
    }

    #[test]
    fn a_dictation_that_arrives_after_the_end_takes_back_its_words() {
        let (mut kept, heard) = kept(clock());
        hear(&mut kept, 10..15);
        kept.settle(15 * SECOND, &reserved(&[]), everything);
        kept.end();
        let late = reserved(&[(1, 13, 18)]);
        kept.take_back(&late);
        kept.take_back(&late);
        let erased = canonical_samples(3 * SECOND)..canonical_samples(5 * SECOND);
        assert_eq!(heard.erased.all(), std::slice::from_ref(&erased));
    }

    #[test]
    fn a_phone_takes_back_the_tail_of_a_fast_microphone_but_not_silence_after_it() {
        let start = 10 * SECOND;
        let arrived = start + Duration::from_millis(21_500);
        let late = phone(arrived);
        for rate in [CANONICAL_SAMPLE_RATE, 48_000] {
            for padded in [false, true] {
                let (mut kept, heard) = kept(clock());
                let block = vec![0.5; (rate / 100) as usize];
                for index in 0..2_000 {
                    kept.hear(start + index * Duration::from_micros(9_995), rate, &block);
                }
                let through = if padded { late.to } else { start + 20 * SECOND };
                kept.settle(through, &reserved(&[]), everything);
                if !padded {
                    kept.take_back(&late);
                }
                kept.end();
                kept.take_back(&late);
                let erased = 296_000..320_000;
                assert_eq!(heard.erased.all(), std::slice::from_ref(&erased));
                let recording = heard.recordings.try_recv().expect("a recording");
                assert_eq!(
                    recording.reader.written(),
                    canonical_samples(through - start)
                );
            }
        }
    }

    #[test]
    fn a_phone_takes_back_written_audio_while_stop_waits_for_the_tap() {
        let (mut kept, heard) = kept(clock());
        let mut openings = Openings::default();
        openings.turn(10 * SECOND, Microphone::Open);
        let stop = 20 * SECOND;
        hear(&mut kept, 10..20);
        let mut settled = reserved(&[]);
        settled.to = stop - SECOND;
        kept.settle(settled.to, &settled, everything);
        assert!(!kept.advance(CaptureStep::Stopping, Duration::MAX, &settled, &openings));
        let late = phone(stop + SECOND / 10);
        assert!(!kept.advance(CaptureStep::Stopping, Duration::MAX, &late, &openings));
        let erased = canonical_samples(Duration::from_millis(7_100))..canonical_samples(9 * SECOND);
        assert_eq!(heard.erased.all(), std::slice::from_ref(&erased));
        assert_eq!(kept.settled_to, stop - SECOND);
        assert_eq!(kept.waiting_samples, CANONICAL_SAMPLE_RATE as usize);
        let mut settled = late;
        settled.to = stop;
        assert!(kept.advance(CaptureStep::Ended(stop), Duration::MAX, &settled, &openings));
        kept.end();
        assert_eq!(heard.seconds()[9], Some(0));
    }

    #[test]
    fn resumed_audio_waits_for_the_pause_before_a_phone_can_take_it_back() {
        let clock = clock();
        let (mut kept, heard) = kept(clock.clone());
        let pause = 20 * SECOND;
        let resume = pause + Duration::from_millis(300);
        let mut openings = Openings::default();
        openings.turn(10 * SECOND, Microphone::Open);
        openings.turn(pause, Microphone::Paused);
        openings.turn(resume, Microphone::Open);
        kept.hear(pause + SECOND / 2, CANONICAL_SAMPLE_RATE, &[0.5; 4_800]);
        let now = pause + Duration::from_millis(1_900);
        let mut settled = reserved(&[]);
        settled.to = now - SECOND;
        kept.advance(CaptureStep::Running(now), pause, &settled, &openings);
        assert!(heard.recordings.try_recv().is_err());
        clock.stop(canonical_samples(10 * SECOND));
        clock.start(resume, canonical_samples(11 * SECOND));
        kept.advance(
            CaptureStep::Running(now),
            Duration::MAX,
            &settled,
            &openings,
        );
        let arrived = pause + Duration::from_millis(3_400);
        kept.take_back(&phone(arrived));
        kept.end();
        let recording = heard.recordings.try_recv().expect("a recording");
        assert_eq!(recording.reader.held_from(), 179_200);
        let erased = 177_600..184_000;
        assert_eq!(heard.erased.all(), std::slice::from_ref(&erased));
    }

    #[test]
    fn a_device_clock_that_runs_fast_or_slow_never_drifts_from_the_session() {
        for drift in [-0.0005, 0.0005] {
            let (mut kept, heard) = kept(clock());
            let block = vec![0.5; 160];
            for index in 0..60_000_u32 {
                let at = f64::from(index) * 0.01 * (1.0 - drift);
                let from = 10 * SECOND + Duration::from_secs_f64(at);
                kept.hear(from, CANONICAL_SAMPLE_RATE, &block);
                if index % 100 == 0 {
                    kept.settle(from, &reserved(&[]), everything);
                }
            }
            let lasted = Duration::from_secs_f64(600.0 * (1.0 - drift));
            kept.settle(10 * SECOND + lasted, &reserved(&[]), everything);
            kept.end();
            let recording = heard.recordings.try_recv().expect("a recording");
            let off = recording
                .reader
                .written()
                .abs_diff(canonical_samples(lasted));
            assert!(off <= 2 * canonical_samples(SLACK), "{drift}: {off}");
        }
    }

    #[test]
    fn a_change_of_microphone_never_hides_that_a_long_wait_lost_audio() {
        let (mut kept, heard) = kept(clock());
        let most = MAX_WAITING.as_secs() as u32;
        hear(&mut kept, 10..100);
        kept.missed.push((100 * SECOND, 103 * SECOND));
        hear(&mut kept, 103..most + 63);
        assert_eq!(
            kept.missed,
            [(100 * SECOND, 103 * SECOND), (10 * SECOND, 60 * SECOND)]
        );
        kept.settle((most + 63) * SECOND, &reserved(&[]), everything);
        kept.end();
        let recording = heard.recordings.try_recv().expect("a recording");
        let lost = std::iter::from_fn(|| recording.gaps.next_through(u64::MAX));
        assert_eq!(lost.map(|gap| gap.lasted.as_secs()).sum::<u64>(), 53);
    }

    #[test]
    fn a_long_pause_drops_nothing_that_waits() {
        let (mut kept, heard) = kept(clock());
        hear(&mut kept, 10..12);
        hear(&mut kept, 5_000..5_001);
        kept.settle(6_000 * SECOND, &reserved(&[]), everything);
        kept.end();
        assert_eq!(heard.seconds()[..2], [Some(10), Some(11)]);
    }

    #[test]
    fn nobody_waits_for_a_recording_once_the_capture_ended() {
        let (mut kept, heard) = kept(clock());
        let mut openings = Openings::default();
        openings.turn(10 * SECOND, Microphone::Open);
        let unsettled = Settled::default();
        assert!(kept.advance(CaptureStep::Stopping, Duration::MAX, &unsettled, &openings));
        assert!(kept.drain(11 * SECOND, &unsettled, &openings));
        kept.end();
        assert!(kept.recorded_to.is_none());
        assert!(matches!(
            heard.recordings.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn an_empty_tail_keeps_the_final_gap_but_only_audio_can_be_taken_back() {
        let clock = clock();
        let (mut kept, heard) = kept(clock.clone());
        hear(&mut kept, 10..11);
        kept.settle(11 * SECOND, &reserved(&[]), everything);
        kept.missed.push((11 * SECOND, 15 * SECOND));
        clock.stop(canonical_samples(3 * SECOND));
        let mut openings = Openings::default();
        openings.turn(10 * SECOND, Microphone::Open);
        let mut settled = reserved(&[]);
        settled.to = 12 * SECOND;
        assert!(kept.drain(15 * SECOND, &settled, &openings));
        kept.end();
        let recording = heard.recordings.try_recv().expect("a recording");
        assert_eq!(recording.reader.written(), canonical_samples(3 * SECOND));
        let gap = recording.gaps.next_through(u64::MAX).expect("a gap");
        assert_eq!(gap.at, canonical_samples(SECOND));
        assert_eq!(gap.lasted, 2 * SECOND);
        kept.take_back(&reserved(&[(1, 11, 16)]));
        assert!(heard.erased.all().is_empty());
        kept.take_back(&reserved(&[(1, 11, 16), (2, 10, 16)]));
        let erased = 0..canonical_samples(SECOND);
        assert_eq!(heard.erased.all(), std::slice::from_ref(&erased));
    }

    #[test]
    fn what_is_said_before_the_clock_goes_on_keeps_its_place() {
        let clock = clock();
        clock.stop(canonical_samples(2 * SECOND));
        let (mut kept, heard) = kept(clock.clone());
        hear(&mut kept, 10..16);
        kept.settle(16 * SECOND, &reserved(&[]), everything);
        // The tap opened again only at 15, and the pause ended at 13.
        clock.start(13 * SECOND, canonical_samples(3 * SECOND));
        kept.settle(17 * SECOND, &reserved(&[]), everything);
        kept.end();
        assert_eq!(
            heard.seconds()[..6],
            [Some(10), Some(11), Some(0), Some(13), Some(14), Some(15)]
        );
    }

    #[allow(clippy::type_complexity, reason = "a closure has no name")]
    fn device(
        opened: Vec<Vec<Duration>>,
    ) -> Device<impl FnMut(Option<&InputDeviceId>) -> Result<TimedMicrophone, CaptureError>> {
        let mut opened = opened.into_iter();
        Device::new(move |_: Option<&InputDeviceId>| {
            let blocks = opened.next().unwrap_or_default();
            Ok(TimedMicrophone::scripted(
                InputDeviceId::new("mic"),
                blocks.into_iter().map(|at| Ok((at, vec![0.5; 160]))),
            ))
        })
    }

    #[test]
    fn a_microphone_that_opens_during_stop_is_released_before_the_next_poll() {
        let (mut kept, _heard) = kept(clock());
        let start = 10 * SECOND;
        let stop = std::cell::Cell::new(None);
        let mut device = Device::new(|_: Option<&InputDeviceId>| {
            stop.set(Some(start + Duration::from_millis(5)));
            Ok(TimedMicrophone::scripted(
                InputDeviceId::new("mic"),
                [Ok((start, vec![0.5; 160]))],
            ))
        });
        device.keep(true, &|| None, &mut kept, start, || stop.get());
        assert!(device.microphone.is_none());
        assert_eq!(kept.waiting_samples, 80);
    }

    #[test]
    fn stop_drains_the_queued_prefix_without_waiting_for_tap_teardown_to_close_the_mic() {
        let clock = SessionClock::default();
        let (mut kept, heard) = kept(clock.clone());
        let start = 10 * SECOND;
        let stop = start + Duration::from_millis(15);
        let mut openings = Openings::default();
        openings.turn(start, Microphone::Open);
        let mut device = device(Vec::new());
        device.microphone = Some(TimedMicrophone::scripted(
            InputDeviceId::new("mic"),
            [
                Ok((start, vec![0.5; 160])),
                Ok((start + SECOND / 100, vec![0.5; 160])),
                Ok((start + SECOND / 50, vec![0.9; 160])),
            ],
        ));
        device.keep(true, &|| None, &mut kept, stop + SECOND, || Some(stop));
        assert!(device.microphone.is_none());
        assert_eq!(kept.waiting_samples, 240);
        clock.start(start, 0);
        let mut settled = reserved(&[]);
        settled.to = start + SECOND / 100;
        assert!(!kept.drain(stop, &settled, &openings));
        settled.to = stop;
        assert!(kept.drain(stop, &settled, &openings));
        kept.end();
        let recording = heard.recordings.try_recv().expect("a recording");
        assert_eq!(recording.reader.written(), 240);
    }

    #[test]
    fn stop_cuts_a_buffered_block_even_if_the_tap_finishes_late() {
        let (mut kept, heard) = kept(clock());
        let mut openings = Openings::default();
        openings.turn(10 * SECOND, Microphone::Open);
        hear(&mut kept, 10..13);
        let stop = 11 * SECOND + SECOND / 2;
        assert!(kept.drain(stop, &reserved(&[]), &openings));
        kept.end();
        let recording = heard.recordings.try_recv().expect("a recording");
        assert_eq!(
            recording.reader.written(),
            canonical_samples(stop - 10 * SECOND)
        );
    }

    #[test]
    fn a_microphone_with_a_high_rate_waits_in_no_more_memory() {
        const RATE: u32 = 384_000;
        let (mut kept, _heard) = kept(clock());
        let second = vec![0.5; RATE as usize];
        for at in 10..90 {
            kept.hear(at * SECOND, RATE, &second);
        }

        let waiting: usize = kept.waiting.iter().map(|block| block.samples.len()).sum();
        assert!(waiting <= 600 * 48_000, "{waiting}");
        let dropped_to = kept.waiting.front().expect("audio waits").from;
        assert_eq!(kept.missed, [(10 * SECOND, dropped_to)]);
    }

    #[test]
    fn a_microphone_that_goes_silent_is_opened_again_and_its_absence_marked() {
        let (mut kept, _heard) = kept(clock());
        let mut device = device(vec![vec![10 * SECOND], vec![], vec![40 * SECOND]]);
        for second in 10..=40 {
            device.keep(true, &|| None, &mut kept, second * SECOND, || None);
        }
        let heard_to = 10 * SECOND + SECOND / 100;
        assert_eq!(kept.missed, [(heard_to, 40 * SECOND)]);

        device.lost = Some(45 * SECOND);
        device.keep(false, &|| None, &mut kept, 50 * SECOND, || None);
        assert_eq!(kept.missed[1], (45 * SECOND, 50 * SECOND));
    }

    #[test]
    fn the_microphone_is_open_only_while_the_session_wants_it() {
        let listen = Some(Listen {
            hears: Hears::Everything,
            probe: None,
        });
        let gate = AudioGate::new(listen.clone(), false);
        // The session goes on, and had audio of the microphone before.
        gate.set_microphone_recorded(true);
        let (opened, opens) = mpsc::channel();
        let clock = SessionClock::default();
        let start = power::time_awake();
        clock.start(start, 0);
        let (recorded, recordings) = mpsc::channel();
        let end = CaptureEnd::default();
        let ending = end.clone();
        let capture = YourSideCapture::spawn_with(
            gate.clone(),
            ReservedAudio::default(),
            clock,
            end,
            || None,
            move |_: Option<&InputDeviceId>| {
                let at = power::time_awake();
                let _ = opened.send(());
                Ok(TimedMicrophone::scripted(
                    InputDeviceId::new("mic"),
                    (0..10).map(move |block| Ok((at + block * SECOND / 100, vec![0.5; 160]))),
                ))
            },
            YourSideEvents {
                recorded: move |recording| {
                    let _ = recorded.send(recording);
                },
                erased: |_| {},
                level: |_| {},
            },
        )
        .expect("a thread");

        thread::sleep(Duration::from_millis(50));
        assert!(opens.try_recv().is_err(), "nobody wants it yet");
        assert!(gate.has_microphone_audio());
        gate.set(listen, Microphone::Open, false);
        opens
            .recv_timeout(5 * SECOND)
            .expect("the microphone opens");
        thread::sleep(Duration::from_millis(150));
        ending.set();
        drop(capture);

        let mut recording = recordings.try_recv().expect("a recording").reader;
        recording.fill().expect("the recording ends well");
        let loud = recording
            .samples()
            .iter()
            .filter(|sample| **sample > 0.4)
            .count();
        assert!((1_500..=1_600).contains(&loud), "{loud}");
    }

    #[test]
    fn audio_lost_before_the_call_was_in_doubt_is_still_marked() {
        let listen = Some(Listen {
            hears: Hears::Everything,
            probe: None,
        });
        let gate = AudioGate::new(listen.clone(), false);
        let clock = SessionClock::default();
        clock.start(power::time_awake(), 0);
        let (recorded, recordings) = mpsc::channel();
        let end = CaptureEnd::default();
        let is_back = Arc::new(AtomicBool::new(false));
        let back = Arc::clone(&is_back);
        let mut is_first = true;
        let capture = YourSideCapture::spawn_with(
            gate.clone(),
            ReservedAudio::default(),
            clock,
            end.clone(),
            || None,
            move |_: Option<&InputDeviceId>| {
                let block = Ok((power::time_awake(), vec![0.5; 160]));
                let steps = match std::mem::take(&mut is_first) {
                    true => vec![block, Err(CaptureError::SourceGone)],
                    false if back.load(Ordering::Relaxed) => vec![block],
                    false => return Err(CaptureError::SourceGone),
                };
                Ok(TimedMicrophone::scripted(InputDeviceId::new("mic"), steps))
            },
            YourSideEvents {
                recorded: move |recording| {
                    let _ = recorded.send(recording);
                },
                erased: |_| {},
                level: |_| {},
            },
        )
        .expect("a thread");

        // Each lasts until all before it is settled.
        for microphone in [Microphone::Open, Microphone::Held, Microphone::Open] {
            gate.set(listen.clone(), microphone, false);
            thread::sleep(Duration::from_millis(1_300));
        }
        is_back.store(true, Ordering::Relaxed);
        thread::sleep(2 * REOPEN_INTERVAL);
        end.set();
        drop(capture);

        let gaps = recordings.try_recv().expect("a recording").gaps;
        let gap = gaps.next_through(u64::MAX).expect("a gap");
        assert!(gap.at < canonical_samples(SECOND / 2), "{gap:?}");
    }
}
