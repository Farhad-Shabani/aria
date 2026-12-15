use std::sync::{Arc, Mutex, mpsc};

use aria_kit::audio::{Recording, RecordingReader};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::FavoredWords;
use aria_voice::stt::{ChunkStream, Emitted, Hypothesis, Language, Recognizer, TranscriptionError};

/// Where finished decodes send the permits that release a stepped replay's
/// strides. Clones share one slot.
#[derive(Clone, Default)]
pub struct Step(Arc<Mutex<Option<mpsc::Sender<()>>>>);

impl Step {
    /// Keep the guard alive throughout replay.
    pub fn replay(&self, samples: Vec<f32>, stride: usize) -> (RecordingReader, Armed<'_>) {
        let (permits, waiting) = mpsc::channel();
        (stepped(samples, stride, waiting), self.arm(permits))
    }

    /// Sends each finished decode's permit to `permits` until the guard
    /// drops.
    fn arm(&self, permits: mpsc::Sender<()>) -> Armed<'_> {
        *self.slot() = Some(permits);
        Armed(self)
    }

    fn release(&self) {
        // The feeder can exit before the last decode.
        if let Some(permits) = self.slot().as_ref() {
            let _ = permits.send(());
        }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<mpsc::Sender<()>>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A replay's claim on a `Step`. Dropping it closes the channel, which ends a
/// feeder still waiting for its next stride, on every exit path.
#[must_use = "dropping it ends the replay after one stride"]
pub struct Armed<'a>(&'a Step);

impl Drop for Armed<'_> {
    fn drop(&mut self) {
        *self.0.slot() = None;
    }
}

/// A recognizer whose every finished decode releases the next stride.
pub struct Stepped<R> {
    inner: R,
    step: Step,
}

impl<R> Stepped<R> {
    pub fn new(inner: R, step: Step) -> Self {
        Self { inner, step }
    }
}

impl<R: Recognizer> Recognizer for Stepped<R> {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        self.inner.validate_language(language, cancel)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        let heard = self.inner.recognize_with(samples, language, cancel);
        self.step.release();
        heard
    }

    fn open_stream(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        let Some(inner) = self.inner.open_stream(language, cancel)? else {
            return Ok(None);
        };
        Ok(Some(Box::new(SteppedStream {
            inner,
            step: self.step.clone(),
        })))
    }

    fn favor(&self, words: &FavoredWords, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        self.inner.favor(words, cancel)
    }
}

/// A native stream stepped the same way: every chunk fed is one decode.
struct SteppedStream {
    inner: Box<dyn ChunkStream>,
    step: Step,
}

impl ChunkStream for SteppedStream {
    fn chunk_samples(&self) -> usize {
        self.inner.chunk_samples()
    }

    fn feed(&mut self, chunk: &[f32]) -> Result<Emitted, TranscriptionError> {
        let heard = self.inner.feed(chunk);
        self.step.release();
        heard
    }
}

/// A short final batch needs EOF to unblock the reader. A full batch must finish
/// decoding before EOF to avoid a race.
fn stepped(samples: Vec<f32>, stride: usize, permits: mpsc::Receiver<()>) -> RecordingReader {
    let (recording, mut push) = Recording::open();
    std::thread::spawn(move || {
        let mut batches = samples.chunks(stride);
        if let Some(first) = batches.next() {
            push.push(first);
        }
        for batch in batches {
            if permits.recv().is_err() {
                push.finish();
                return;
            }
            push.push(batch);
        }
        if !samples.is_empty() && samples.len().is_multiple_of(stride) {
            let _ = permits.recv();
        }
        push.finish();
    });
    recording
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRIDE: u64 = 1_600;

    fn replay(samples: usize) -> (mpsc::SyncSender<()>, RecordingReader) {
        let (permits, waiting) = mpsc::sync_channel(0);
        let recording = stepped(vec![0.0; samples], STRIDE as usize, waiting);
        (permits, recording)
    }

    struct Silent;

    impl Recognizer for Silent {
        fn validate_language(
            &self,
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _samples: &[f32],
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            Ok(Hypothesis::new(""))
        }
    }

    #[test]
    fn each_finished_decode_releases_one_stride_until_disarmed() {
        let step = Step::default();
        let stepped = Stepped::new(Silent, step.clone());
        let decode = || {
            stepped
                .recognize_with(&[], &Language::Automatic, &CancelToken::never())
                .expect("silence decodes")
        };
        let (permits, waiting) = mpsc::channel();

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _armed = step.arm(permits);
            decode();
            decode();
            panic!("a hearing that unwinds");
        }));
        decode();

        assert!(unwound.is_err());
        assert_eq!(waiting.try_recv(), Ok(()));
        assert_eq!(waiting.try_recv(), Ok(()));
        assert_eq!(waiting.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn stepped_forwards_favored_words() {
        #[derive(Default)]
        struct Remembering(Mutex<Vec<FavoredWords>>);

        impl Recognizer for Remembering {
            fn validate_language(
                &self,
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                _samples: &[f32],
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                unreachable!("nothing is decoded")
            }

            fn favor(
                &self,
                words: &FavoredWords,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                self.0.lock().unwrap().push(words.clone());
                Ok(())
            }
        }

        let inner = Arc::new(Remembering::default());
        let stepped = Stepped::new(Arc::clone(&inner), Step::default());
        let words = FavoredWords::new(["Qwen"]);

        stepped.favor(&words, &CancelToken::never()).unwrap();

        assert_eq!(*inner.0.lock().unwrap(), [words]);
    }

    #[test]
    fn a_stepped_replay_releases_one_stride_per_decode() {
        let (permits, mut recording) = replay(16_000);

        recording
            .fill_through(STRIDE)
            .expect("the first stride is pushed up front");
        assert_eq!(recording.held_to(), STRIDE);

        for release in 2..=16_000 / STRIDE {
            permits
                .send(())
                .expect("the feeder is waiting for a permit");
            recording
                .fill_through(release * STRIDE)
                .expect("one permit releases exactly one stride");
            assert_eq!(recording.held_to(), release * STRIDE);
        }
        assert!(
            !recording.reached_end(),
            "a full last batch waits for its decode before the end"
        );
        permits
            .send(())
            .expect("the feeder waits for the last decode");
        recording.fill().expect("that permit ends the recording");
        assert!(recording.reached_end());
        assert_eq!(recording.held_to(), 16_000);
    }

    #[test]
    fn a_short_last_batch_ends_the_recording_without_a_permit() {
        let (permits, mut recording) = replay(2_500);

        permits
            .send(())
            .expect("the feeder waits for the first decode");

        recording
            .fill()
            .expect("the short batch ends the recording");
        assert!(recording.reached_end());
        assert_eq!(recording.held_to(), 2_500);
    }

    #[test]
    fn closing_the_permits_finishes_the_recording() {
        let (permits, mut recording) = replay(16_000);

        drop(permits);

        recording
            .fill()
            .expect("the feeder finishes once the permits close");
        assert!(recording.reached_end(), "an abandoned replay cannot hang");
        assert_eq!(recording.held_to(), STRIDE);
    }
}
