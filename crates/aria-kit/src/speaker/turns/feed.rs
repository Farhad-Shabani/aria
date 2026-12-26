use std::time::Duration;

use super::{SpeakerTracker, Timeline};
use crate::audio::{CaptureError, RecordingReader, RecordingWaker, canonical_samples};
use crate::primitives::error_chain;
use crate::voice_activity::{SpeechDetector, SpeechMap, VoiceActivityDetector};

/// Feeds one recording to its speech detector and then to its tracker, on
/// a fork of its own, so turns are cut where the audio pauses, not where a
/// decoder finalizes. The tracker hears only what the detector has scored.
pub struct TurnFeed<V, K> {
    audio: RecordingReader,
    speech: SpeechDetector<V>,
    /// Where the next sample handed to the detector sits.
    spoken_to: u64,
    tracker: Option<K>,
}

/// How far [`TurnFeed::hear_ahead`] got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ahead {
    Heard,
    /// Nothing was left to hear: wait with [`TurnFeed::wait_for_audio`].
    Idle,
    /// Capture ended, and the detector and any tracker heard all of it.
    Ended,
}

impl<V: VoiceActivityDetector, K: SpeakerTracker> TurnFeed<V, K> {
    /// Forks `recording`, so call it before anything reads from it: the fork
    /// starts where the reader stands. `speech` and `tracker` must start at
    /// `recording.held_from()`.
    pub fn start(
        recording: &mut RecordingReader,
        speech: SpeechDetector<V>,
        tracker: Option<K>,
    ) -> Self {
        let audio = recording.fork_window();
        // The fork reads on its own thread from here on. Until its first
        // read, a lockstep replay would not wait for it.
        audio.hold_lockstep();
        let from = audio.held_from();
        debug_assert_eq!(
            speech.map().reached(),
            from,
            "the detector starts at the fork"
        );
        debug_assert!(
            tracker
                .as_ref()
                .is_none_or(|tracker| tracker.heard_to() == from),
            "the tracker starts at the fork"
        );
        Self {
            audio,
            speech,
            spoken_to: from,
            tracker,
        }
    }

    /// The first sample the feed still holds: where the recording starts,
    /// until the feed has heard some of it.
    pub fn held_from(&self) -> u64 {
        self.audio.held_from()
    }

    pub fn speech(&self) -> &SpeechMap {
        self.speech.map()
    }

    /// `None` when no tracker runs.
    pub fn timeline(&self) -> Option<&Timeline> {
        self.tracker.as_ref().map(SpeakerTracker::timeline)
    }

    /// Stops judging voices. The detector goes on, and the audio only the
    /// tracker still needed is freed.
    pub fn drop_tracker(&mut self) {
        self.tracker = None;
        self.release();
    }

    /// Paced by a decoder: the detector, then the tracker, hear the audio up
    /// to stream `position`. Words a decoder has read never end past where
    /// it read, so their turns are cut by then. Returns whether the
    /// recording reached `position`.
    pub fn hear_through(&mut self, position: u64) -> bool {
        let filled = self.audio.fill_through(position);
        let reached = filled.as_ref().is_ok_and(|reached| *reached);
        self.speak(filled.map(drop), position);
        self.track_through(position);
        reached
    }

    /// Scores available audio with the speech detector and finishes the map at capture end.
    pub fn hear_speech_ahead(&mut self) -> Ahead {
        let before = self.spoken_to;
        let filled = self.audio.fill_available();
        self.speak(filled, u64::MAX);
        if self.tracker.is_none() {
            self.release();
        }
        if self.audio.reached_end() {
            self.speech.finish();
            return Ahead::Ended;
        }
        if self.spoken_to != before {
            Ahead::Heard
        } else {
            Ahead::Idle
        }
    }

    /// Advances the tracker by at most `piece` of already-scored audio. A
    /// tracker more than `max_lag` behind the detector first skips to it.
    pub fn hear_voices_ahead(&mut self, piece: Duration, max_lag: Option<Duration>) -> Ahead {
        let before = self.tracker.as_ref().map(SpeakerTracker::heard_to);
        if let Some(max_lag) = max_lag {
            self.catch_up(max_lag);
        }
        let through = self.tracker.as_ref().map_or(self.spoken_to, |tracker| {
            tracker.heard_to() + canonical_samples(piece)
        });
        self.track_through(through);
        // Judged by what moved, not by why: a stage that stops hearing, for
        // whatever reason, cannot keep the feed spinning.
        if self.tracker.as_ref().map(SpeakerTracker::heard_to) != before {
            return Ahead::Heard;
        }
        if self.audio.reached_end() {
            return Ahead::Ended;
        }
        Ahead::Idle
    }

    /// Paced by itself: the detector takes all the audio that has arrived,
    /// the tracker at most `piece` of it. A tracker more than `max_lag`
    /// behind the detector first skips to it.
    pub fn hear_ahead(&mut self, piece: Duration, max_lag: Option<Duration>) -> Ahead {
        let was_finished = self.speech.map().is_finished();
        let speech = self.hear_speech_ahead();
        let voices = self.hear_voices_ahead(piece, max_lag);
        if speech == Ahead::Heard || (!was_finished && speech == Ahead::Ended) {
            Ahead::Heard
        } else {
            voices
        }
    }

    /// Waits up to `timeout` for audio not heard yet, for capture to end,
    /// or for `stopped`. A stop that rings [`Self::waker`] ends the wait at
    /// once; one that is only polled is seen at the timeout.
    pub fn wait_for_audio(&self, timeout: Duration, stopped: impl Fn() -> bool) {
        self.audio.wait_for_audio(timeout, stopped);
    }

    /// Wakes a [`Self::wait_for_audio`] in progress.
    pub fn waker(&self) -> RecordingWaker {
        self.audio.waker()
    }

    /// Hears the rest of the recording with the speech detector, waiting for
    /// capture to end, and marks the speech map finished.
    pub fn finish_speech(&mut self) {
        let filled = self.audio.fill();
        self.speak(filled, u64::MAX);
        self.speech.finish();
    }

    /// Runs the tracker through the remaining audio and judges any open turn.
    pub fn finish_voices(&mut self) {
        self.track_through(u64::MAX);
        if let Some(tracker) = &mut self.tracker {
            tracker.finish();
        }
    }

    /// Hears the rest of the recording, waiting for capture to end, and
    /// judges what is still open, so every held segment can be decided.
    pub fn hear_rest(&mut self) {
        self.finish_speech();
        self.finish_voices();
    }

    /// Forgets the map, and the tracker's timeline, before `at`, though
    /// never what the detector or the tracker still reads.
    pub fn forget_before(&mut self, at: u64) {
        let at = match &mut self.tracker {
            Some(tracker) => tracker.forget_before(at),
            None => at.min(self.spoken_to),
        };
        self.speech.forget_before(at);
    }

    fn speak(&mut self, filled: Result<(), CaptureError>, position: u64) {
        // A failed capture ends the recording; what it held is still heard.
        if let Err(error) = filled {
            tracing::debug!(error = %error_chain(&error), "the voice feed heard capture end early");
        }
        let end = position.min(self.audio.held_to()).max(self.spoken_to);
        if !self.speech.map().is_broken()
            && let Err(error) = self.speech.hear(self.audio.span(self.spoken_to..end))
        {
            tracing::warn!(
                error = %error_chain(&error),
                "voice-activity inference failed; no more speech can be told apart"
            );
        }
        self.spoken_to = end;
    }

    fn catch_up(&mut self, max_lag: Duration) {
        if let Some(tracker) = &mut self.tracker
            && self.spoken_to.saturating_sub(tracker.heard_to()) > canonical_samples(max_lag)
        {
            tracker.skip_to(self.speech.map(), self.spoken_to);
        }
    }

    /// The tracker hears up to stream `position`, but never past the audio
    /// the detector has had.
    fn track_through(&mut self, position: u64) {
        if let Some(tracker) = &mut self.tracker {
            let start = tracker.heard_to();
            let end = position.min(self.spoken_to).max(start);
            tracker.hear(self.speech.map(), self.audio.span(start..end));
        }
        self.release();
    }

    /// Frees the audio both the detector and the tracker are done with.
    fn release(&mut self) {
        let heard = self
            .tracker
            .as_ref()
            .map_or(self.spoken_to, SpeakerTracker::heard_to);
        self.audio.release_before(heard.min(self.spoken_to));
    }
}

#[cfg(test)]
mod tests {
    use super::super::VoiceprintTracker;
    use super::*;
    use crate::speaker::turns::testing::*;
    use crate::speaker::{Diarizer, LevelSegmenter};

    #[test]
    fn a_feed_without_a_tracker_frees_what_the_detector_heard() {
        let mut recording = RecordingReader::from_samples(&[0.5; SECOND]);
        let speech = SpeechDetector::new(Loud, 0);
        let mut feed = TurnFeed::start(
            &mut recording,
            speech,
            None::<VoiceprintTracker<'_, VoiceByLevel>>,
        );

        assert_eq!(
            feed.hear_ahead(Duration::from_millis(100), None),
            Ahead::Heard
        );

        assert_eq!(feed.held_from(), SECOND as u64);
    }

    #[test]
    fn a_feed_holds_a_lockstep_replay_back_before_it_first_hears() {
        use crate::audio::{
            AudioCapture, Inputs, RecordingMode, ReplayPace, Source, StopSignal, WavReplayCapture,
            canonical_fixture,
        };
        let directory = tempfile::tempdir().unwrap();
        let replay = WavReplayCapture::new(
            Duration::from_secs(10),
            &canonical_fixture(directory.path()),
            ReplayPace::Lockstep,
        )
        .unwrap();
        let mut recording = replay
            .start(
                RecordingMode::UntilStopped,
                Source::Microphone(Inputs::Local),
                StopSignal::never(),
            )
            .unwrap();
        let _feed = TurnFeed::start(
            &mut recording,
            SpeechDetector::new(Loud, 0),
            None::<VoiceprintTracker<'_, VoiceByLevel>>,
        );

        let written = recording.wait_elsewhere(
            || false,
            || {
                std::thread::sleep(Duration::from_millis(100));
                recording.written()
            },
        );

        assert_eq!(written, 0, "the replay waits for the feed's first read");
    }

    #[test]
    fn a_feed_whose_tracker_breaks_still_ends() {
        // The detector hears NaN as silence, but the segmenter cannot keep it
        // as evidence, so the timeline breaks on the first frame.
        let mut recording = RecordingReader::from_samples(&[f32::NAN; SECOND]);
        let mut models = enrolled();
        let tracker = VoiceprintTracker::owner_only(&mut models.diarizer, LevelSegmenter, 0)
            .expect("an owner is enrolled");
        let mut feed = TurnFeed::start(&mut recording, SpeechDetector::new(Loud, 0), Some(tracker));

        let mut steps = 0;
        while feed.hear_ahead(Duration::from_millis(100), None) != Ahead::Ended {
            steps += 1;
            assert!(steps < 100, "the feed keeps hearing nothing");
        }

        assert!(feed.timeline().expect("a tracker runs").is_broken());
    }

    #[test]
    fn a_tracker_further_behind_than_the_lag_allows_skips_to_the_detector() {
        let piece = Duration::from_millis(100);
        for (max_lag, reached) in [
            (None, canonical_samples(piece)),
            (Some(Duration::from_secs(1)), 3 * SECOND as u64),
        ] {
            let mut recording = RecordingReader::from_samples(&[OWN_LEVEL; 3 * SECOND]);
            let mut diarizer = Diarizer::new(VoiceByLevel, vec![]);
            let tracker = VoiceprintTracker::numbering(&mut diarizer, 0);
            let mut feed =
                TurnFeed::start(&mut recording, SpeechDetector::new(Loud, 0), Some(tracker));

            feed.hear_ahead(piece, max_lag);

            let timeline = feed.timeline().expect("a tracker runs");
            assert_eq!(timeline.reached(), reached, "{max_lag:?}");
        }
    }
}
