use std::sync::atomic::{AtomicUsize, Ordering};

use aria_kit::backend::BackendError;
use aria_kit::cancel::CancelToken;
use aria_voice::stt::{
    Hypothesis, Language, Recognizer, Stream, TranscriptionError, WindowOpening,
};

use crate::engine::StreamPlan;

pub(crate) fn speech(directory: &std::path::Path) -> std::path::PathBuf {
    let audio = directory.join("speech.wav");
    crate::write_entry(
        &audio,
        include_bytes!("../../../../aria-kit/tests/fixtures/speech.wav"),
    );
    audio
}

#[cfg(all(feature = "latency-bench", target_os = "macos"))]
pub(crate) const PACING: aria_bench_driver::Pacing = aria_bench_driver::Pacing {
    origin: aria_bench_driver::Origin::Press,
    release_delay_ms: 100,
    chunk_samples: 1_600,
};

pub(crate) fn plan() -> StreamPlan {
    StreamPlan {
        stream: Stream::Agreement {
            cadence: aria_stt::parakeet::CADENCE,
            opening: WindowOpening::Anywhere,
            decodes_any_length: true,
        },
        stride: aria_stt::parakeet::CADENCE.stride_samples(),
    }
}

pub(crate) struct Scripted {
    text: &'static str,
    fails_from: usize,
    decodes: AtomicUsize,
}

impl Scripted {
    pub(crate) fn hearing(text: &'static str) -> Box<dyn Recognizer> {
        Box::new(Self {
            text,
            fails_from: usize::MAX,
            decodes: AtomicUsize::new(0),
        })
    }

    pub(crate) fn failing_from(text: &'static str, fails_from: usize) -> Box<dyn Recognizer> {
        Box::new(Self {
            text,
            fails_from,
            decodes: AtomicUsize::new(0),
        })
    }
}

impl Recognizer for Scripted {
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
        if self.decodes.fetch_add(1, Ordering::SeqCst) >= self.fails_from {
            return Err(TranscriptionError::Inference {
                backend: "scripted",
                source: BackendError::Unusable("scripted to fail".to_owned()),
            });
        }
        Ok(Hypothesis::new(self.text))
    }
}
