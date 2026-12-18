//! Paced replay of one trial's audio through the product's pushed-audio
//! capture, on the clock the field observer reads.

use std::convert::Infallible;
use std::ops::Range;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use aria_bench_driver::{ChunkSend, Origin, Pacing};
use aria_kit::audio::{
    AudioCapture, CANONICAL_SAMPLE_RATE, CaptureError, PushedCapture, RecordingMode,
    RecordingReader, Source, StopSignal,
};
use aria_kit::voice_activity::SileroVad;

use crate::Unsupported;

const SAMPLE_NANOS: u64 = 1_000_000_000 / CANONICAL_SAMPLE_RATE as u64;

/// Reads `CLOCK_UPTIME_RAW`, which only macOS has.
#[derive(Clone, Copy)]
pub(crate) struct Uptime(Raw);

#[cfg(target_os = "macos")]
type Raw = ();
#[cfg(not(target_os = "macos"))]
type Raw = Infallible;

impl Uptime {
    pub(crate) fn raw() -> Result<Self, Unsupported> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self(()))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(Unsupported(
                "latency jobs read CLOCK_UPTIME_RAW, which needs macOS".to_owned(),
            ))
        }
    }

    pub(crate) fn now_ns(self) -> u64 {
        #[cfg(target_os = "macos")]
        {
            cidre::time::Clock::UptimeRaw.time_nsec_np()
        }
        #[cfg(not(target_os = "macos"))]
        {
            match self.0 {}
        }
    }
}

/// One trial's input: silence, then its audio, then silence until release.
pub(crate) struct Input {
    padding: u64,
    audio: Vec<i16>,
}

impl Input {
    pub(crate) const fn new(padding: u64, audio: Vec<i16>) -> Self {
        Self { padding, audio }
    }

    /// Where the padded audio ends.
    pub(crate) fn end(&self) -> u64 {
        self.padding.saturating_add(self.audio.len() as u64)
    }

    fn samples(&self, range: Range<u64>) -> Vec<i16> {
        range
            .map(|at| {
                at.checked_sub(self.padding)
                    .and_then(|at| usize::try_from(at).ok())
                    .and_then(|at| self.audio.get(at))
                    .copied()
                    .unwrap_or(0)
            })
            .collect()
    }
}

/// Fixed chunks of the original timeline, up to release. Each chunk is due
/// when its last sample would have been spoken, so changing the chunk size
/// never moves a spoken end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Schedule {
    chunk: u64,
    release: u64,
}

/// Chunks that go out together, no earlier than `at_ns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub(crate) samples: Range<u64>,
    pub(crate) chunks: u64,
    pub(crate) at_ns: u64,
}

impl Schedule {
    pub(crate) fn new(pacing: Pacing, end: u64) -> Self {
        Self {
            chunk: u64::from(pacing.chunk_samples),
            release: pacing.release(end),
        }
    }

    /// The chunks due by readiness go out as one batch when capture is
    /// ready; each later chunk goes out alone when due.
    pub(crate) fn batches(self, origin_ns: u64, ready_ns: u64) -> impl Iterator<Item = Batch> {
        let chunks = (0..self.release.div_ceil(self.chunk))
            .map(move |index| index * self.chunk..((index + 1) * self.chunk).min(self.release));
        let backlog = chunks
            .clone()
            .take_while(|chunk| due_ns(origin_ns, chunk.end) <= ready_ns)
            .count() as u64;
        let prefix = (backlog > 0).then(|| Batch {
            samples: 0..(backlog * self.chunk).min(self.release),
            chunks: backlog,
            at_ns: ready_ns,
        });
        let backlog = usize::try_from(backlog).unwrap_or(usize::MAX);
        prefix
            .into_iter()
            .chain(chunks.skip(backlog).map(move |samples| Batch {
                at_ns: due_ns(origin_ns, samples.end),
                samples,
                chunks: 1,
            }))
    }
}

const fn due_ns(origin_ns: u64, sample: u64) -> u64 {
    origin_ns.saturating_add(sample.saturating_mul(SAMPLE_NANOS))
}

/// Cues the replay thread waits for, in this order.
pub(crate) enum Cue {
    /// The driver is about to start the press.
    Pressed(u64),
    /// Capture is ready for audio.
    Ready(u64),
}

/// Takes pushed audio as the product does, and tells the replay thread when
/// capture is ready.
pub(crate) struct PacedCapture {
    capture: Arc<PushedCapture<SileroVad>>,
    clock: Uptime,
    cues: Sender<Cue>,
}

impl PacedCapture {
    pub(crate) const fn new(
        capture: Arc<PushedCapture<SileroVad>>,
        clock: Uptime,
        cues: Sender<Cue>,
    ) -> Self {
        Self {
            capture,
            clock,
            cues,
        }
    }
}

impl AudioCapture for PacedCapture {
    fn start(
        &self,
        mode: RecordingMode,
        source: Source,
        stop: StopSignal,
    ) -> Result<RecordingReader, CaptureError> {
        let Source::Pushed(feed) = source else {
            return Err(CaptureError::PushedUnsupported);
        };
        let recording = self.capture.start(mode, feed, stop)?;
        // The replay thread outlives every press, so this fails only if it
        // panicked, which joining it reports.
        drop(self.cues.send(Cue::Ready(self.clock.now_ns())));
        Ok(recording)
    }
}

/// What a replay did, on the uptime clock.
#[derive(Debug, Default)]
pub(crate) struct Replayed {
    /// `None` when capture never got ready.
    pub(crate) start: Option<Start>,
    pub(crate) release_ns: Option<u64>,
    pub(crate) late_ns: u64,
    pub(crate) chunks: u64,
    pub(crate) sends: Vec<ChunkSend>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Start {
    /// Sample 0 of the padded audio was due here.
    pub(crate) origin_ns: u64,
    pub(crate) ready_ns: u64,
}

/// The replay thread's end of one trial.
pub(crate) struct Replay<'t> {
    pub(crate) input: &'t Input,
    pub(crate) schedule: Schedule,
    pub(crate) origin: Origin,
    pub(crate) clock: Uptime,
    pub(crate) cues: Receiver<Cue>,
    /// Disconnects once capture ends.
    pub(crate) capturing: Receiver<Infallible>,
    pub(crate) feed: Sender<Vec<i16>>,
}

impl Replay<'_> {
    /// Sends each batch when due, never waiting on readers, then closes
    /// the feed at release, which ends capture.
    pub(crate) fn run(self) -> Replayed {
        let Ok(Cue::Pressed(pressed_ns)) = self.cues.recv() else {
            return Replayed::default();
        };
        let Ok(Cue::Ready(ready_ns)) = self.cues.recv() else {
            return Replayed::default();
        };
        let origin_ns = match self.origin {
            Origin::Press => pressed_ns,
            Origin::Capture => ready_ns,
        };
        let mut replayed = Replayed {
            start: Some(Start {
                origin_ns,
                ready_ns,
            }),
            ..Replayed::default()
        };
        for batch in self.schedule.batches(origin_ns, ready_ns) {
            let end = batch.samples.end;
            let samples = self.input.samples(batch.samples);
            if !self.wait_until(batch.at_ns) {
                return replayed;
            }
            let sent_ns = self.clock.now_ns();
            if self.feed.send(samples).is_err() {
                return replayed;
            }
            replayed.late_ns = replayed.late_ns.max(sent_ns.saturating_sub(batch.at_ns));
            replayed.chunks += batch.chunks;
            replayed.sends.push(ChunkSend { end, sent_ns });
        }
        drop(self.feed);
        replayed.release_ns = Some(self.clock.now_ns());
        replayed
    }

    /// Whether capture still runs at `at_ns`.
    fn wait_until(&self, at_ns: u64) -> bool {
        loop {
            let now_ns = self.clock.now_ns();
            if now_ns >= at_ns {
                return true;
            }
            match self
                .capturing
                .recv_timeout(Duration::from_nanos(at_ns - now_ns))
            {
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return false,
                Ok(never) => match never {},
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn pacing(release_delay_ms: u32, chunk_samples: u32) -> Pacing {
        Pacing {
            origin: Origin::Press,
            release_delay_ms,
            chunk_samples,
        }
    }

    fn batches(schedule: Schedule, origin_ns: u64, ready_ns: u64) -> Vec<(Range<u64>, u64, u64)> {
        schedule
            .batches(origin_ns, ready_ns)
            .map(|batch| (batch.samples, batch.chunks, batch.at_ns))
            .collect()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_capture_origin_replay_counts_its_first_chunk_from_readiness() {
        use std::sync::mpsc;

        let clock = Uptime::raw().unwrap();
        let input = Input::new(0, vec![0; 48]);
        let (cues, cued) = mpsc::channel();
        let (_capturing, captured) = mpsc::channel();
        let (feed, _fed) = mpsc::channel();
        let replay = Replay {
            input: &input,
            schedule: Schedule::new(pacing(0, 16), input.end()),
            origin: Origin::Capture,
            clock,
            cues: cued,
            capturing: captured,
            feed,
        };
        let ready_ns = clock.now_ns();
        cues.send(Cue::Pressed(ready_ns.saturating_sub(1_000 * MS)))
            .unwrap();
        cues.send(Cue::Ready(ready_ns)).unwrap();

        let replayed = replay.run();

        assert_eq!(replayed.start.map(|start| start.origin_ns), Some(ready_ns));
        let first = &replayed.sends[0];
        assert_eq!(first.end, 16, "{replayed:?}");
        assert!(first.sent_ns >= ready_ns + MS, "{replayed:?}");
    }

    #[test]
    fn each_chunk_is_due_when_its_last_sample_was_spoken() {
        let origin_ns = 7 * MS;
        let schedule = Schedule::new(pacing(0, 1_600), 4_000);

        let sent = batches(schedule, origin_ns, origin_ns);

        assert_eq!(
            sent,
            [
                (0..1_600, 1, origin_ns + 100 * MS),
                (1_600..3_200, 1, origin_ns + 200 * MS),
                (3_200..4_000, 1, origin_ns + 250 * MS),
            ]
        );
    }

    #[test]
    fn chunks_due_before_readiness_go_out_together_when_capture_is_ready() {
        let schedule = Schedule::new(pacing(0, 1_600), 8_000);
        let ready_ns = 250 * MS;

        let sent = batches(schedule, 0, ready_ns);

        assert_eq!(
            sent,
            [
                (0..3_200, 2, ready_ns),
                (3_200..4_800, 1, 300 * MS),
                (4_800..6_400, 1, 400 * MS),
                (6_400..8_000, 1, 500 * MS),
            ]
        );
    }

    #[test]
    fn a_release_due_before_readiness_is_sent_whole_at_readiness() {
        let schedule = Schedule::new(pacing(100, 1_600), 3_000);

        let sent = batches(schedule, 0, 10_000 * MS);

        assert_eq!(sent, [(0..4_600, 3, 10_000 * MS)]);
    }

    #[test]
    fn silence_follows_the_audio_until_release_splits_the_last_chunk() {
        let input = Input::new(2, vec![5, 6, 7]);
        let schedule = Schedule::new(pacing(1, 8), input.end());

        let sent = batches(schedule, 0, 0);

        assert_eq!(
            sent.iter()
                .map(|(samples, ..)| samples.clone())
                .collect::<Vec<_>>(),
            [0..8, 8..16, 16..21]
        );
        assert_eq!(input.samples(0..8), [0, 0, 5, 6, 7, 0, 0, 0]);
        assert_eq!(input.samples(16..21), [0; 5]);
    }
}
