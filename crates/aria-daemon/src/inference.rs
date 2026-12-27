//! What the desktop and a paired inference server exchange, independent of
//! the wire encoding.

use aria_voice::stt::{Language, TranscriptUpdate};

/// Uploads are mono PCM16 at this rate, so sample positions are wire units.
const SAMPLE_RATE: u64 = 16_000;
/// 600 s default recording limit plus up to 1 s of pre-press audio.
pub(crate) const MAX_AUDIO_SECONDS: u64 = 601;
pub(crate) const MAX_AUDIO_SAMPLES: u64 = MAX_AUDIO_SECONDS * SAMPLE_RATE;
pub(crate) const MAX_AUDIO_BYTES: usize = MAX_AUDIO_SAMPLES as usize * 2;
pub(crate) const MAX_AUDIO_MESSAGE_BYTES: usize = 256 * 1024;
/// Bounds one provisional, one finalized segment, and the cumulative transcript.
pub(crate) const MAX_TEXT_BYTES: usize = 128 * 1024;
/// An update can carry a segment and the completed transcript together.
pub(crate) const MAX_RESPONSE_BYTES: usize = 2 * MAX_TEXT_BYTES + 1024;
pub(crate) const MAX_ENGINE_NAME_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Strategy {
    Whole,
    Streaming,
}

#[derive(Clone)]
pub(crate) struct Start {
    pub(crate) engine: String,
    pub(crate) language: Language,
    pub(crate) strategy: Strategy,
    pub(crate) accepts_inferred_sources: bool,
}

/// What a server runs. Every engine recognizes whole recordings, so
/// `strategy` names the strongest one it supports.
pub(crate) struct Info {
    pub(crate) engine: String,
    pub(crate) strategy: Strategy,
    pub(crate) full_context: bool,
}

#[derive(Clone)]
pub(crate) struct Completion {
    pub(crate) text: String,
    pub(crate) engine: String,
}

pub(crate) enum Event {
    Update {
        update: TranscriptUpdate,
        retained_from: u64,
        decoded_to: u64,
        words_settled: bool,
        completed: Option<Box<Completion>>,
    },
    Complete(Completion),
}
