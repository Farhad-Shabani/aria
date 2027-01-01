//! In-process recognition through whisper.cpp bindings.
//!
//! Each decoded word carries whisper.cpp's token timing, which the
//! streaming path reads.
//!
//! ```no_run
//! use aria_stt::{whisper::Whisper, prelude::*};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let transcription = Transcription::streaming(Whisper::load("model")?)
//!     .with(VocabularyMatcher::new(["aria-stt", "Cargo.toml"])?);
//! let mut session = Session::microphone(&transcription, &Language::Automatic)?;
//!
//! // Committed words arrive as you speak and are never revised.
//! while let Some(words) = session.next_finalized()? {
//!     print!("{}", words.as_str());
//! }
//!
//! let transcript = session.finish()?;
//! # Ok(())
//! # }
//! ```
//!
//! For audio you already hold, [`crate::Transcription::transcribe_file`] decodes a
//! WAV in one call. Streaming runs at [`CADENCE`].

pub use whisper_rs::install_logging_hooks;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
    WhisperTokenId,
};

use aria_kit::backend::{BackendError, ModelDownload, Unpack};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    Cadence, Engine, Hypothesis, Language, Languages, Recognizer, SILENCE_FLOOR, SpeechModel,
    Stream, StreamingEngine, TimedWord, TranscriptionError, WindowOpening, check_cancelled,
    english_only, validate_model_file, word_timings,
};

/// Names this engine under `stt.backend` and in its own errors.
pub const NAME: &str = "whisper";

/// large-v3-turbo, quantized to 8 bits.
pub const MODEL: SpeechModel = SpeechModel {
    files: &[ModelDownload {
        file_name: "ggml-large-v3-turbo-q8_0.bin",
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo-q8_0.bin",
        bytes: 874_188_075,
        sha256: "317eb69c11673c9de1e1f0d459b253999804ec71ac4c23c17ecf5fbe24e259a1",
        unpack: Unpack::Plain,
    }],
    languages: Languages {
        codes: LANGUAGE_CODES,
        detects: true,
    },
};

/// Every language in whisper.cpp's table, by the codes in use now. Whisper
/// names three of them `no`, `tl` and `jw`.
const LANGUAGE_CODES: &[&str] = &[
    "af", "am", "ar", "as", "az", "ba", "be", "bg", "bn", "bo", "br", "bs", "ca", "cs", "cy", "da",
    "de", "el", "en", "es", "et", "eu", "fa", "fi", "fil", "fo", "fr", "gl", "gu", "ha", "haw",
    "he", "hi", "hr", "ht", "hu", "hy", "id", "is", "it", "ja", "jv", "ka", "kk", "km", "kn", "ko",
    "la", "lb", "ln", "lo", "lt", "lv", "mg", "mi", "mk", "ml", "mn", "mr", "ms", "mt", "my", "nb",
    "ne", "nl", "nn", "oc", "pa", "pl", "ps", "pt", "ro", "ru", "sa", "sd", "si", "sk", "sl", "sn",
    "so", "sq", "sr", "su", "sv", "sw", "ta", "te", "tg", "th", "tk", "tr", "tt", "uk", "ur", "uz",
    "vi", "yi", "yo", "yue", "zh",
];

const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const BACKEND: &str = NAME;
const DECODE_THREADS_FALLBACK: std::ffi::c_int = 4;
/// whisper.cpp reports token times in centiseconds.
const TOKEN_TIME_UNITS_PER_SECOND: f32 = 100.0;
/// Whisper's own silence rule: a segment is noise the model put words to only
/// when the no-speech probability is high and the words are also unlikely.
/// whisper.cpp copies the window's no-speech probability onto every segment
/// it decodes there, so the probability alone drops clear speech.
const NO_SPEECH_THRESHOLD: f32 = 0.6;
const LOG_PROBABILITY_THRESHOLD: f32 = -1.0;
/// One loudness frame: 512 samples, about 32 ms.
const LOUDNESS_FRAME_SAMPLES: usize = 512;
// Whisper's silence score alone can miss steady noise.
const SPEECH_OVER_NOISE: f32 = 10.0;
// Require sustained sound to exclude brief clicks.
const SPEECH_FRAMES: usize = 3;
const QUIETEST_SPEECH: f32 = 1e-6;
const NOISE_FRAME_DIVISOR: usize = 10;
/// Metal is the one GPU backend Cargo links, on macOS only.
const GPU_BACKEND: &str = "Metal";

/// The one-second stride allows time for decoding. The twenty-second cap
/// keeps the buffer inside Whisper's thirty-second window.
pub const CADENCE: Cadence = Cadence::from_millis(1000, 20000);

/// On macOS, drop every `Whisper` before the process exits. ggml's Metal
/// teardown aborts the process when a model is still loaded, so an engine in
/// a `static` or on a thread still running at exit turns a clean exit into
/// SIGABRT.
pub struct Whisper {
    /// One resident decoding state: per-request states fail to encode on
    /// Metal after the first is freed, and re-init Metal buffers each run.
    /// Cost: the last transcript stays in memory between requests.
    state: Mutex<WhisperState>,
    /// The first special token id. Segment text leaves special tokens out,
    /// so the word timings must too.
    eot: WhisperTokenId,
    languages: ModelLanguages,
    speech_check: SpeechCheck,
}

#[derive(Clone, Copy)]
enum ModelLanguages {
    /// A `.en` model decodes English whatever the request names, so other
    /// languages are refused rather than ignored.
    English,
    /// How many languages the model has tokens for. Older models lack the
    /// newest one, whose ID there would read as the translate token.
    Multilingual { count: std::ffi::c_int },
}

impl ModelLanguages {
    fn from_context(context: &WhisperContext) -> Self {
        if !context.is_multilingual() {
            return Self::English;
        }
        Self::Multilingual {
            count: context.token_translate() - context.token_sot() - 1,
        }
    }

    /// The code of whisper.cpp's that names `language` to this model.
    fn code(self, language: &Language) -> Result<&str, TranscriptionError> {
        let Language::Specific(code) = language else {
            return Ok(language.as_str());
        };
        let Self::Multilingual { count } = self else {
            english_only(BACKEND, language)?;
            return Ok(code.primary());
        };
        let known = match code.primary() {
            "nb" => "no",
            "fil" => "tl",
            "jv" => "jw",
            primary => primary,
        };
        if whisper_rs::get_lang_id(known).is_some_and(|id| id < count) {
            return Ok(known);
        }
        Err(TranscriptionError::UnsupportedLanguage {
            backend: BACKEND,
            language: code.as_str().to_owned(),
        })
    }
}

#[derive(Clone)]
pub struct WhisperConfig {
    /// The ggml model file.
    pub model: PathBuf,
    pub speech_check: SpeechCheck,
}

impl WhisperConfig {
    pub fn new(model: impl Into<PathBuf>) -> Self {
        Self {
            model: model.into(),
            speech_check: SpeechCheck::default(),
        }
    }
}

/// Who checks for speech before Whisper decodes a window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpeechCheck {
    /// Whisper checks volume. Below the silence floor, quiet speech must
    /// stand out from the background noise.
    #[default]
    Loudness,
    /// The caller must check for speech. Whisper accepts any nonempty window.
    Caller,
}

impl SpeechCheck {
    fn admits(self, samples: &[f32]) -> bool {
        match self {
            Self::Loudness => audible(samples),
            Self::Caller => !samples.is_empty(),
        }
    }
}

impl Whisper {
    /// Loads the model once; it stays resident for every recognition.
    pub fn load(model: impl Into<PathBuf>) -> Result<Self, TranscriptionError> {
        Self::load_from(WhisperConfig::new(model), &CancelToken::never())
    }
}

impl Engine for Whisper {
    const NAME: &'static str = NAME;
    const MODEL: SpeechModel = MODEL;

    type Config = WhisperConfig;

    fn check_from(config: &WhisperConfig) -> Result<PathBuf, TranscriptionError> {
        validate_model_file(config.model.clone(), BACKEND)
    }

    fn load_from(config: WhisperConfig, cancel: &CancelToken) -> Result<Self, TranscriptionError> {
        check_cancelled(cancel)?;
        let model = Self::check_from(&config)?;
        let mut parameters = WhisperContextParameters::default();
        parameters.use_gpu(gpu_backend().is_some());
        let context = WhisperContext::new_with_params(&model, parameters)
            .map_err(|source| load_failed(&model, source))?;
        let state = context
            .create_state()
            .map_err(|source| load_failed(&model, source))?;
        check_cancelled(cancel)?;
        Ok(Self {
            state: Mutex::new(state),
            eot: context.token_eot(),
            languages: ModelLanguages::from_context(&context),
            speech_check: config.speech_check,
        })
    }
}

impl StreamingEngine for Whisper {
    // Measured on twelve long recordings: opened on lead-ins, it reads 70
    // wrong words against 47.
    const STREAM: Stream = Stream::Agreement {
        cadence: CADENCE,
        opening: WindowOpening::Anywhere,
        decodes_any_length: true,
    };
}

impl Recognizer for Whisper {
    fn validate_language(
        &self,
        language: &Language,
        _cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        self.languages.code(language).map(drop)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        check_cancelled(cancel)?;
        let language = self.languages.code(language)?;
        if !self.speech_check.admits(samples) {
            return Ok(Hypothesis::new(""));
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        run_inference(&mut state, language, samples, cancel)?;
        collect_transcript(&state, self.eot)
    }
}

/// The GPU backend linked into whisper.cpp, if any. whisper-rs reports no
/// runtime backend, so a GPU that fails to initialize and falls back to the
/// CPU still reads as present.
pub fn gpu_backend() -> Option<&'static str> {
    let linked = whisper_rs::print_system_info();
    linked
        .contains(&format!("{GPU_BACKEND} : "))
        .then_some(GPU_BACKEND)
}

fn load_failed(model: &Path, source: whisper_rs::WhisperError) -> TranscriptionError {
    TranscriptionError::Load {
        backend: BACKEND,
        model: model.display().to_string(),
        source: BackendError::engine(source),
    }
}

fn inference_failed(source: whisper_rs::WhisperError) -> TranscriptionError {
    TranscriptionError::Inference {
        backend: BACKEND,
        source: BackendError::engine(source),
    }
}

fn run_inference(
    state: &mut WhisperState,
    language: &str,
    samples: &[f32],
    cancel: &CancelToken,
) -> Result<(), TranscriptionError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let params = decode_params(language, &cancelled);
    let result = run_with_cancellation(&cancelled, cancel, || state.full(params, samples));
    match result {
        Ok(_decoded_segments) => Ok(()),
        Err(_aborted) if cancelled.load(Ordering::Acquire) => Err(TranscriptionError::Cancelled),
        Err(error) => Err(inference_failed(error)),
    }
}

fn decode_params<'language>(
    language: &'language str,
    cancelled: &Arc<AtomicBool>,
) -> FullParams<'language, 'static> {
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_language(Some(language));
    params.set_n_threads(decode_threads());
    params.set_token_timestamps(true);
    params.set_suppress_nst(true);
    let abort_flag = Arc::clone(cancelled);
    // Pre-boxed on purpose: whisper-rs 0.16 stores the callback as
    // `Box<dyn FnMut() -> bool>` but its C trampoline casts back to the
    // caller's type. A bare closure is misread as the box and aborts at
    // random; this exact type makes the cast sound.
    let abort_when_cancelled: Box<dyn FnMut() -> bool> =
        Box::new(move || abort_flag.load(Ordering::Acquire));
    params.set_abort_callback_safe(abort_when_cancelled);
    params
}

// whisper.cpp defaults to four threads regardless of core count, so pass the
// real count.
fn decode_threads() -> std::ffi::c_int {
    std::thread::available_parallelism()
        .map(|cores| cores.get() as std::ffi::c_int)
        .unwrap_or(DECODE_THREADS_FALLBACK)
}

fn audible(samples: &[f32]) -> bool {
    let mut powers = Vec::with_capacity(samples.len() / LOUDNESS_FRAME_SAMPLES);
    for frame in samples.chunks(LOUDNESS_FRAME_SAMPLES) {
        let power = frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32;
        if power >= SILENCE_FLOOR {
            return true;
        }
        // A partial frame can't count toward the minimum duration.
        if frame.len() == LOUDNESS_FRAME_SAMPLES {
            powers.push(power);
        }
    }
    if powers.len() < SPEECH_FRAMES {
        return false;
    }
    let speech = (window_noise(&powers) * SPEECH_OVER_NOISE).max(QUIETEST_SPEECH);
    powers
        .windows(SPEECH_FRAMES)
        .any(|run| run.iter().all(|&power| power > speech))
}

fn window_noise(powers: &[f32]) -> f32 {
    let mut powers = powers.to_vec();
    // The quietest frame alone could be a dropout.
    let rank = (powers.len() / NOISE_FRAME_DIVISOR).max(1);
    let (_, noise, _) = powers.select_nth_unstable_by(rank, f32::total_cmp);
    *noise
}

/// The segments' text and the timing of each word in it. Segments join with
/// a space, so a word never spans two.
fn collect_transcript(
    state: &WhisperState,
    eot: WhisperTokenId,
) -> Result<Hypothesis, TranscriptionError> {
    let mut text = String::new();
    let mut words = Vec::new();
    let mut silent_segments = 0_usize;
    for segment in state.as_iter() {
        let spoken = segment.to_str_lossy().map_err(inference_failed)?;
        let spoken = spoken.trim();
        if spoken.is_empty() {
            continue;
        }
        let mut tokens = Vec::new();
        let mut log_probabilities = Vec::new();
        for index in 0..segment.n_tokens() {
            let Some(token) = segment.get_token(index) else {
                continue;
            };
            if token.token_id() >= eot {
                continue;
            }
            let timed = token.token_data();
            let timing = TimedWord {
                start: timed.t0 as f32 / TOKEN_TIME_UNITS_PER_SECOND,
                end: timed.t1 as f32 / TOKEN_TIME_UNITS_PER_SECOND,
            };
            log_probabilities.push(timed.plog);
            tokens.push((token.to_str_lossy().map_err(inference_failed)?, timing));
        }
        if is_silence(segment.no_speech_probability(), &log_probabilities) {
            silent_segments += 1;
            continue;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(spoken);
        words.extend(word_timings(
            tokens.iter().map(|(text, timing)| (text.as_ref(), *timing)),
        ));
    }
    if silent_segments > 0 {
        tracing::debug!(silent_segments, "dropped segments that read as silence");
    }
    Ok(Hypothesis::with_words(text, words))
}

fn is_silence(no_speech_probability: f32, log_probabilities: &[f32]) -> bool {
    let unlikely_words = log_probabilities.is_empty()
        || (log_probabilities.iter().sum::<f32>() / log_probabilities.len() as f32)
            < LOG_PROBABILITY_THRESHOLD;
    no_speech_probability > NO_SPEECH_THRESHOLD && unlikely_words
}

/// Runs `inference` while a watcher mirrors `cancel` into the flag
/// the abort callback reads; the watcher stops when inference returns.
fn run_with_cancellation<T: Send>(
    cancelled: &AtomicBool,
    cancel: &CancelToken,
    inference: impl FnOnce() -> T + Send,
) -> T {
    let finished = AtomicBool::new(false);
    thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !finished.load(Ordering::Acquire) {
                if cancel.is_cancelled() {
                    cancelled.store(true, Ordering::Release);
                    return;
                }
                thread::park_timeout(CANCEL_POLL_INTERVAL);
            }
        });
        let result = inference();
        finished.store(true, Ordering::Release);
        watcher.thread().unpark();
        result
    })
}

#[cfg(test)]
mod tests {
    use aria_kit::transcription::LanguageCode;

    use super::*;

    #[test]
    fn the_linked_gpu_backend_follows_the_cargo_target() {
        let expected = cfg!(target_os = "macos").then_some("Metal");
        assert_eq!(gpu_backend(), expected);
    }

    fn window(noise: f32, sound: f32, frames: usize) -> Vec<f32> {
        let mut samples = vec![noise; 16_000];
        let start = 10 * LOUDNESS_FRAME_SAMPLES;
        samples[start..start + frames * LOUDNESS_FRAME_SAMPLES].fill(sound);
        samples
    }

    #[test]
    fn quiet_audio_needs_three_full_frames_above_the_noise() {
        assert!(!audible(&window(0.0005, 0.003, 2)), "a click is too short");
        assert!(audible(&window(0.0005, 0.003, 3)));
        assert!(!audible(&window(0.0005, 0.0015, 10)), "9.5 dB over");
        assert!(audible(&window(0.0005, 0.00165, 10)), "10.4 dB over");
        assert!(!audible(&window(0.0, 0.0005, 3)), "under -60 dBFS");
    }

    #[test]
    fn a_cut_short_frame_does_not_lengthen_a_click() {
        let mut click = vec![0.0; 30 * LOUDNESS_FRAME_SAMPLES];
        click.extend(vec![0.003; 2 * LOUDNESS_FRAME_SAMPLES + 1]);

        assert!(!audible(&click));
        assert!(!audible(&[0.003; 2 * LOUDNESS_FRAME_SAMPLES]));
        assert!(audible(&[0.03; LOUDNESS_FRAME_SAMPLES - 1]));
    }

    #[test]
    fn a_dropout_in_a_short_window_is_not_its_noise() {
        let mut steady = vec![0.003; 8 * LOUDNESS_FRAME_SAMPLES];
        steady.extend([0.0; LOUDNESS_FRAME_SAMPLES]);

        assert!(!audible(&steady));
    }

    #[test]
    fn only_a_caller_that_checks_for_speech_has_steady_quiet_audio_decoded() {
        let steady = window(0.003, 0.003, 0);

        assert!(!SpeechCheck::Loudness.admits(&[]));
        assert!(!SpeechCheck::Loudness.admits(&[0.0; 16_000]));
        assert!(!SpeechCheck::Loudness.admits(&steady));
        assert!(SpeechCheck::Caller.admits(&steady));
        assert!(!SpeechCheck::Caller.admits(&[]));
    }

    #[test]
    fn a_segment_is_silence_only_when_its_words_are_also_unlikely() {
        let confident = [-0.1, -0.3, -0.2];
        let doubtful = [-1.5, -2.0, -1.2];

        assert!(
            !is_silence(0.72, &confident),
            "a window-wide no-speech score must not drop clear speech"
        );
        assert!(is_silence(0.72, &doubtful));
        assert!(!is_silence(0.2, &doubtful));
        assert!(is_silence(0.72, &[]));
    }

    #[test]
    fn an_english_only_model_refuses_other_languages() {
        let french = Language::Specific(LanguageCode::new("fr").expect("fr is a valid code"));

        assert!(ModelLanguages::English.code(&Language::ENGLISH).is_ok());
        assert!(ModelLanguages::English.code(&Language::Automatic).is_ok());
        assert!(matches!(
            ModelLanguages::English.code(&french),
            Err(TranscriptionError::UnsupportedLanguage { backend, language })
                if backend == BACKEND && language == "fr"
        ));
    }

    #[test]
    fn a_multilingual_model_reads_a_region_as_its_language_and_refuses_an_unknown_code() {
        let read = |count, code: &str| {
            ModelLanguages::Multilingual { count }
                .code(&code.parse().unwrap())
                .map(str::to_owned)
        };

        assert_eq!(read(100, "en-us").unwrap(), "en");
        assert_eq!(read(100, "auto").unwrap(), "auto");
        assert_eq!(read(100, "yue").unwrap(), "yue");
        for (count, code) in [(100, "xx"), (100, "auto-us"), (99, "yue")] {
            assert!(matches!(
                read(count, code),
                Err(TranscriptionError::UnsupportedLanguage { language, .. }) if language == code
            ));
        }
    }

    #[test]
    fn the_shipped_model_lists_every_language_whisper_knows() {
        let known: std::collections::BTreeSet<_> = LANGUAGE_CODES
            .iter()
            .map(|code| {
                let language = code.parse().unwrap();
                let named = ModelLanguages::Multilingual { count: 100 }
                    .code(&language)
                    .unwrap()
                    .to_owned();
                whisper_rs::get_lang_id(&named).unwrap()
            })
            .collect();

        assert_eq!(known, (0..=whisper_rs::get_lang_max_id()).collect());
    }

    #[test]
    fn cancelled_load_stops_before_model_validation() {
        let cancel = CancelToken::new();
        cancel.cancel();

        let outcome = Whisper::load_from(WhisperConfig::new("/nonexistent/model.bin"), &cancel);

        assert!(matches!(outcome, Err(TranscriptionError::Cancelled)));
    }
}
