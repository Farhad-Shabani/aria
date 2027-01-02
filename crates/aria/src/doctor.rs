//! Checks settings, model paths, permissions, and daemon readiness
//! using this shell's environment. Models are checked without loading weights;
//! a passing check does not guarantee that inference will succeed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::audio::{WavReplayCapture, check_fallback_input_device};
use crate::primitives::error_chain;
use aria_daemon::RELAY_SERVICE_TYPE;
use aria_daemon::config::{DaemonConfig, RelayConfig, WakeConfig, WakeWordOverride};
use aria_daemon::ipc::{
    ClientError, DaemonClient, HISTORY_HEALTH_SERVICE, HOTKEY_HEALTH_SERVICE, Liveness, ProbeError,
    SpeechModelStatus, WAKE_WORD_HEALTH_SERVICE, probe_daemon,
};
use aria_kit::segmentation::Engine as SegmentationEngine;
use aria_kit::speaker::Engine as SpeakerEngine;
use aria_platform::hotkey::{HotkeyState, PlatformHotkeyListener};
use aria_platform::runtime::{PreparedRuntimePaths, RuntimeError};
use aria_provider::ModelCheck;
use aria_segmentation::pyannote::Pyannote;
use aria_settings::WakeEngine;
use aria_settings::config::ConfigError;
use aria_settings::{CheckedSettings, LlmCleanupTarget, Settings};
use aria_speaker::wespeaker::WeSpeaker;
use aria_voice::config::{
    CaptureConfig, DictationConfig, SpeakerConfig, SttBackend, SystemTranscriptionConfig,
};
use aria_voice::dictation::{LlmCleanup, LlmCleanupError};
use aria_voice::history::{HistoryFiles, Store as HistoryStore};
use aria_voice::stt::{Language, TranscriptionError, check_language, check_model};
use aria_wake::livekit::{Config as LiveKitConfig, LiveKitWakeWord};
use aria_wake::openwakeword::{Config as OpenWakeWordConfig, OpenWakeWord};

const SETTINGS: &str = "settings";
const RUNTIME_DIRECTORY: &str = "runtime directory";
const AUDIO_CAPTURE: &str = "audio capture";
const SPEECH_MODEL: &str = "speech model";
const WAKE_WORD_MODEL: &str = "wake-word model";
const SPEAKER_MODEL: &str = "speaker model";
const SEGMENTATION_MODEL: &str = "segmentation model";
const SYSTEM_TRANSCRIPTION: &str = "system audio transcription";
const PHONE: &str = "phone";
const DAEMON: &str = "daemon";
const HISTORY: &str = "history";
const ARIA_KEY: &str = "aria key";
const CLEANUP_MODEL: &str = "cleanup model";

const SETTINGS_FAILED: &str = "not checked: the settings failed to load";

/// Bounds the probe when no relay accepts connections.
const RELAY_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

pub struct Report {
    pub checks: Vec<Check>,
}

pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// Optional, still starting, or not checked. Never sets the exit code.
    Warning,
    Failed,
}

impl Report {
    pub fn has_failure(&self) -> bool {
        self.checks
            .iter()
            .any(|check| check.status == Status::Failed)
    }
}

/// A check whose dependency failed is left unchecked rather than failed, so
/// one broken setting does not read as five broken things.
pub fn diagnose() -> Report {
    // The report describes what is configured, never what a command would
    // force on top of it.
    let loaded_settings = load_settings();
    let loaded_config = loaded_settings
        .as_ref()
        .map(|(settings, home)| DaemonConfig::load(settings, home, WakeWordOverride::Inherit));
    let config_ref = match &loaded_config {
        Ok(config) => config.as_ref(),
        Err(error) => Err(*error),
    };
    let settings_view = loaded_settings.as_ref().ok().and_then(|(settings, home)| {
        Settings::from_file(settings)
            .ok()
            .map(|s| (s, home.as_path()))
    });
    let prepared = PreparedRuntimePaths::for_current_user();
    let mut daemon_probe = prepared.as_ref().ok().map(|paths| ProbedDaemon {
        socket: paths.socket_path(),
        result: probe_daemon(paths.socket_path()),
    });

    Report {
        checks: vec![
            settings_check(config_ref),
            runtime_directory(prepared.as_ref()),
            audio_capture(config_ref.ok().map(|config| &config.dictation)),
            stt_model(config_ref.ok().map(|config| &config.dictation)),
            wake_word_model(config_ref.ok().map(|config| &config.wake)),
            speaker_model(loaded_settings.as_ref()),
            segmentation_model(loaded_settings.as_ref()),
            system_transcription(loaded_settings.as_ref()),
            relay(config_ref.ok().map(|config| config.relay)),
            daemon_from_probe(
                daemon_probe.as_mut(),
                config_ref.ok().map(|config| &config.wake),
            ),
            history(settings_view.as_ref(), daemon_probe.as_mut()),
            aria_key(loaded_settings.as_ref()),
            cleanup_model(settings_view.as_ref()),
        ],
    }
}

fn load_settings() -> Result<(CheckedSettings, PathBuf), ConfigError> {
    let home = aria_settings::config::home_directory()?;
    let settings = aria_settings::load(&home)?;
    Ok((settings, home))
}

fn settings_check(config: Result<&DaemonConfig, &ConfigError>) -> Check {
    match config {
        Ok(config) => Check::ok(
            SETTINGS,
            format!(
                "{}, backend {}, wake {}",
                settings_file(),
                config.dictation.stt.backend_name(),
                wake_status(&config.wake),
            ),
        ),
        Err(error) => Check::failed(SETTINGS, error_chain(error)),
    }
}

fn settings_file() -> String {
    match crate::primitives::user_home::resolve() {
        Ok(home) => {
            let path = aria_settings::default_path(&home);
            if path.is_file() {
                path.display().to_string()
            } else {
                format!("no {}, using defaults", path.display())
            }
        }
        Err(error) => error_chain(&error),
    }
}

fn runtime_directory(paths: Result<&PreparedRuntimePaths, &RuntimeError>) -> Check {
    match paths {
        Ok(paths) => Check::ok(RUNTIME_DIRECTORY, paths.directory().display().to_string()),
        Err(error) => Check::failed(RUNTIME_DIRECTORY, error_chain(error)),
    }
}

fn audio_capture(config: Option<&DictationConfig>) -> Check {
    match config {
        Some(config) => capture_source(&config.capture, config.dictation_timeouts.recording()),
        None => Check::warning(AUDIO_CAPTURE, SETTINGS_FAILED),
    }
}

fn capture_source(capture: &CaptureConfig, recording_timeout: Duration) -> Check {
    match capture {
        CaptureConfig::Microphone => match check_fallback_input_device() {
            Ok(device) => Check::ok(AUDIO_CAPTURE, device),
            Err(error) => Check::failed(AUDIO_CAPTURE, error_chain(&error)),
        },
        CaptureConfig::WavFile { path, .. } => {
            match WavReplayCapture::check(path, recording_timeout) {
                Ok(fixture) => Check::ok(AUDIO_CAPTURE, format!("replaying {}", fixture.display())),
                Err(error) => Check::failed(AUDIO_CAPTURE, error_chain(&error)),
            }
        }
    }
}

fn stt_model(config: Option<&DictationConfig>) -> Check {
    match config {
        Some(config) => match aria_settings::config::home_directory() {
            Ok(home) => model(&config.stt, &config.stt_language, &home),
            Err(error) => Check::failed(SPEECH_MODEL, error_chain(&error)),
        },
        None => Check::warning(SPEECH_MODEL, SETTINGS_FAILED),
    }
}

fn model(stt: &SttBackend, language: &Language, home: &Path) -> Check {
    let engine = match stt {
        SttBackend::Local(engine) => {
            aria_voice::stt::resolve_parakeet_fallback(engine.clone(), home)
        }
        SttBackend::Server(_) => return server(home),
    };
    let checked =
        check_model(&engine).and_then(|detail| check_language(&engine, language).map(|()| detail));
    match checked {
        Ok(detail) => Check::ok(SPEECH_MODEL, detail),
        Err(error @ TranscriptionError::UnsupportedLanguage { .. }) => Check::failed(
            SPEECH_MODEL,
            format!(
                "{}; set stt.language to the language this model writes",
                error_chain(&error)
            ),
        ),
        Err(error) => Check::failed(SPEECH_MODEL, error_chain(&error)),
    }
}

/// The daemon reaches only the server its pin names.
fn server(home: &Path) -> Check {
    match aria_daemon::paired_server(home) {
        Ok(Some(paired)) => Check::ok(
            SPEECH_MODEL,
            format!("server {}; no local speech model", paired.endpoint),
        ),
        Ok(None) => Check::failed(
            SPEECH_MODEL,
            "no server is paired; run `aria remote pair` first",
        ),
        Err(error) => Check::failed(SPEECH_MODEL, error_chain(&error)),
    }
}

fn wake_status(wake: &WakeConfig) -> &'static str {
    match wake {
        WakeConfig::Disabled => "disabled",
        WakeConfig::Enabled { backend, .. } => backend.name(),
    }
}

fn wake_word_model(wake: Option<&WakeConfig>) -> Check {
    match wake {
        Some(WakeConfig::Disabled) => Check::warning(WAKE_WORD_MODEL, "disabled"),
        Some(WakeConfig::Enabled {
            backend,
            classifier,
            threshold,
        }) => {
            let resolved = match backend {
                WakeEngine::OpenWakeWord => OpenWakeWordConfig::new(classifier, *threshold)
                    .map_err(|error| error_chain(&error))
                    .and_then(|config| {
                        OpenWakeWord::check_from(&config).map_err(|error| error_chain(&error))
                    }),
                WakeEngine::LiveKit => LiveKitConfig::new(classifier, *threshold)
                    .map_err(|error| error_chain(&error))
                    .and_then(|config| {
                        LiveKitWakeWord::check_from(&config).map_err(|error| error_chain(&error))
                    }),
            };
            match resolved {
                Ok(files) => Check::ok(
                    WAKE_WORD_MODEL,
                    format!(
                        "{} with {} and {}",
                        files.classifier.display(),
                        files.melspectrogram.display(),
                        files.embedding.display()
                    ),
                ),
                Err(detail) => Check::failed(WAKE_WORD_MODEL, detail),
            }
        }
        None => Check::warning(WAKE_WORD_MODEL, SETTINGS_FAILED),
    }
}

/// A missing speaker model warns because transcription still works without labels.
fn speaker_model(settings: Result<&(CheckedSettings, PathBuf), &ConfigError>) -> Check {
    let resolved = settings
        .map(|(settings, home)| SpeakerConfig::load(&settings.speaker, home))
        .map_err(|error| error_chain(error))
        .and_then(|config| {
            WeSpeaker::check_from(&aria_speaker::wespeaker::Config {
                model: config.model,
            })
            .map_err(|error| error_chain(&error))
        });
    match resolved {
        Ok(model) => Check::ok(SPEAKER_MODEL, model.display().to_string()),
        Err(detail) => Check::warning(
            SPEAKER_MODEL,
            format!("{detail}; transcripts stay unlabeled"),
        ),
    }
}

/// A missing segmentation model warns: system transcription still names speakers, less
/// reliably, and dictation still types every voice.
fn segmentation_model(settings: Result<&(CheckedSettings, PathBuf), &ConfigError>) -> Check {
    let resolved = settings
        .map(|(settings, home)| SpeakerConfig::load(&settings.speaker, home))
        .map_err(|error| error_chain(error))
        .and_then(|config| {
            Pyannote::check_from(&aria_segmentation::pyannote::Config {
                model: config.segmentation_model,
            })
            .map_err(|error| error_chain(&error))
        });
    match resolved {
        Ok(model) => Check::ok(SEGMENTATION_MODEL, model.display().to_string()),
        Err(detail) => Check::warning(
            SEGMENTATION_MODEL,
            format!(
                "{detail}; Transcription names speakers by guess, and Only type my voice cannot run"
            ),
        ),
    }
}

/// System transcription accepts any engine that streams. A config or model it can't
/// use warns, because dictation still works without it.
fn system_transcription(settings: Result<&(CheckedSettings, PathBuf), &ConfigError>) -> Check {
    let resolved = settings
        .map_err(|error| error_chain(error))
        .and_then(|(settings, home)| {
            let language = &settings.choices().transcription_language;
            let config = SystemTranscriptionConfig::load(settings, language, home)
                .map_err(|error| error_chain(&error))?;
            let engine =
                aria_voice::stt::resolve_system_transcription_fallback(config.engine, home);
            Ok((engine, language, home))
        });
    let (engine, language, home) = match resolved {
        Ok(resolved) => resolved,
        Err(detail) => {
            return Check::warning(
                SYSTEM_TRANSCRIPTION,
                format!(
                    "{detail}; set transcription.backend to one of {} to transcribe your Mac's audio",
                    aria_settings::config::backend::STREAMING.join(", ")
                ),
            );
        }
    };
    let backend = engine.backend_name();
    match engine.check_model(language) {
        Ok(()) => {
            let transcripts = home.join(aria_settings::TRANSCRIPTS_DIRECTORY);
            Check::ok(
                SYSTEM_TRANSCRIPTION,
                format!("{backend} writing to {}", transcripts.display()),
            )
        }
        Err(error) => Check::warning(
            SYSTEM_TRANSCRIPTION,
            format!(
                "{}; Transcription can't start until the {backend} model is in place",
                error_chain(&error)
            ),
        ),
    }
}

/// The relay is optional, so nothing here fails.
fn relay(config: Option<RelayConfig>) -> Check {
    let Some(config) = config else {
        return Check::warning(PHONE, SETTINGS_FAILED);
    };
    let Some(port) = config.port() else {
        return Check::warning(
            PHONE,
            "disabled; run `aria settings set phone.enabled on` to take recordings from an iPhone or Apple Watch"
                .to_owned(),
        );
    };
    // Asked, not assumed: a lost port or unusable pairing file only logs, and
    // the daemon serves on happily without a relay. Reporting the
    // settings would call that healthy.
    if !relay_is_listening(port) {
        return Check::warning(
            PHONE,
            format!(
                "nothing is listening on port {port}; the daemon is not running, \
                 something else took the port, or its pairing file is unusable"
            ),
        );
    }
    Check::ok(
        PHONE,
        format!("listening on port {port}, advertised as {RELAY_SERVICE_TYPE}"),
    )
}

/// A plain TCP connect to the loopback side of the relay's own port. It says
/// something is accepting there, which is the question, and costs no gRPC.
fn relay_is_listening(port: u16) -> bool {
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};

    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, RELAY_PROBE_TIMEOUT).is_ok()
}

struct ProbedDaemon<'a> {
    socket: &'a Path,
    result: Result<Liveness, ProbeError>,
}

fn daemon_from_probe(probe: Option<&mut ProbedDaemon<'_>>, wake: Option<&WakeConfig>) -> Check {
    let Some(probe) = probe else {
        return Check::warning(DAEMON, "not checked: the runtime directory failed");
    };
    match &mut probe.result {
        Ok(Liveness::Ready(client)) => running_daemon(probe.socket, client, wake),
        Ok(Liveness::Starting(_)) => {
            Check::warning(DAEMON, format!("starting at {}", probe.socket.display()))
        }
        Ok(Liveness::NotRunning(_)) => not_running(probe.socket, wake),
        Err(error) => Check::failed(DAEMON, error_chain(error)),
    }
}

#[cfg(test)]
fn daemon_at(socket: &Path, wake: Option<&WakeConfig>) -> Check {
    let mut probe = ProbedDaemon {
        socket,
        result: probe_daemon(socket),
    };
    daemon_from_probe(Some(&mut probe), wake)
}

fn history(loaded: Option<&(Settings, &Path)>, probe: Option<&mut ProbedDaemon<'_>>) -> Check {
    let Some((settings, home)) = loaded else {
        return Check::warning(HISTORY, SETTINGS_FAILED);
    };
    if !settings.history_enabled {
        return Check::ok(HISTORY, "disabled");
    }
    let db_path = home
        .join(aria_voice::history::DIRECTORY)
        .join(aria_voice::history::DB_FILE);
    match probe.map(|probe| &mut probe.result) {
        Some(Ok(Liveness::Ready(client))) => {
            history_online(&db_path, client.check_service_ready(HISTORY_HEALTH_SERVICE))
        }
        Some(Ok(Liveness::Starting(_))) => {
            Check::warning(HISTORY, "not checked: the daemon is starting")
        }
        Some(Ok(Liveness::NotRunning(_)) | Err(_)) | None => check_history_files(home),
    }
}

fn history_online(db_path: &Path, result: Result<(), ClientError>) -> Check {
    match result {
        Ok(()) => Check::ok(HISTORY, db_path.display().to_string()),
        Err(ClientError::NotProvided) => Check::warning(
            HISTORY,
            "not checked: the running daemon does not report history health",
        ),
        Err(ClientError::NotServing) => Check::failed(
            HISTORY,
            format!(
                "unavailable at {}; dictations are not being saved to history",
                db_path.display()
            ),
        ),
        Err(error) => Check::warning(
            HISTORY,
            format!("status unreadable: {}", error_chain(&error)),
        ),
    }
}

fn check_history_files(home: &Path) -> Check {
    let dir = home.join(aria_voice::history::DIRECTORY);
    let db = dir.join(aria_voice::history::DB_FILE);
    match HistoryStore::check(&dir) {
        Ok(HistoryFiles::NotCreated) => Check::ok(
            HISTORY,
            format!("not created yet; will be stored at {}", db.display()),
        ),
        Ok(HistoryFiles::Ready) => Check::ok(
            HISTORY,
            format!("{} (daemon not running; database not opened)", db.display()),
        ),
        Err(error) => Check::failed(
            HISTORY,
            format!("{}: {}", db.display(), error_chain(&error)),
        ),
    }
}

fn running_daemon(socket: &Path, client: &mut DaemonClient, wake: Option<&WakeConfig>) -> Check {
    if wake_is_enabled(wake)
        && let Err(error) = client.check_service_ready(WAKE_WORD_HEALTH_SERVICE)
    {
        return Check::failed(
            DAEMON,
            format!(
                "running at {}, but wake-word monitoring is unavailable: {}",
                socket.display(),
                error_chain(&error)
            ),
        );
    }
    // An older daemon reports no model, and its load blocked startup.
    match client.speech_model_status() {
        Ok(Some(SpeechModelStatus::Failed)) => {
            return Check::failed(
                DAEMON,
                format!(
                    "running at {}, but its speech model isn't available; the next press starts loading it again",
                    socket.display()
                ),
            );
        }
        Ok(Some(SpeechModelStatus::Loading)) => {
            return Check::warning(
                DAEMON,
                format!(
                    "running at {}, still loading its speech model",
                    socket.display()
                ),
            );
        }
        Ok(Some(SpeechModelStatus::Ready) | None) => {}
        Err(error) => {
            return Check::warning(
                DAEMON,
                format!(
                    "running at {}, but its speech model status is unreadable: {}",
                    socket.display(),
                    error_chain(&error)
                ),
            );
        }
    }
    // A missing Accessibility grant is the expected first-run state, so an
    // unarmed hotkey warns with the fix instead of failing.
    if client.check_service_ready(HOTKEY_HEALTH_SERVICE).is_err() {
        // An older daemon reports no state. On macOS its reason then names
        // Accessibility.
        let state = client.hotkey_state().ok().flatten();
        return Check::warning(
            DAEMON,
            format!(
                "running at {}, but {}",
                socket.display(),
                hotkey_unarmed_reason(state)
            ),
        );
    }
    Check::ok(
        DAEMON,
        format!("running at {}{}", socket.display(), serving_suffix(wake)),
    )
}

fn serving_suffix(wake: Option<&WakeConfig>) -> &'static str {
    if wake_is_enabled(wake) {
        "; wake-word monitoring and the dictation hotkey are serving"
    } else {
        "; the dictation hotkey is armed"
    }
}

/// Why the dictation hotkey is not armed, and the fix when one exists.
pub fn hotkey_unarmed_reason(state: Option<HotkeyState>) -> String {
    match load_settings() {
        Ok((settings, _home)) => PlatformHotkeyListener::unarmed_reason(settings.aria_key(), state),
        Err(error) => format!("the settings file could not be read: {error}"),
    }
}

fn wake_is_enabled(wake: Option<&WakeConfig>) -> bool {
    matches!(wake, Some(WakeConfig::Enabled { .. }))
}

fn not_running(socket: &Path, wake: Option<&WakeConfig>) -> Check {
    let needs = if wake_is_enabled(wake) {
        "wake-word monitoring and the dictation hotkey need"
    } else {
        "the dictation hotkey needs"
    };
    Check::failed(
        DAEMON,
        format!(
            "not running at {}; {needs} the persistent daemon: `aria service install`",
            socket.display()
        ),
    )
}

/// Modifier Keys acts before any app sees a key. Pressing a remapped Aria
/// key never fires the hotkey. Only a key remapped onto the Aria key can.
fn aria_key(settings: Result<&(CheckedSettings, PathBuf), &ConfigError>) -> Check {
    match settings {
        Ok((settings, _home)) => match PlatformHotkeyListener::remap(settings.aria_key()) {
            Some(remap) => Check::warning(
                ARIA_KEY,
                remap_detail(remap.key(), remap.destination(), remap.senders()),
            ),
            None => Check::ok(ARIA_KEY, "reaches Aria unchanged"),
        },
        Err(_) => Check::warning(ARIA_KEY, SETTINGS_FAILED),
    }
}

fn remap_detail(key: &str, destination: &str, senders: &[&str]) -> String {
    let sent_by = match senders {
        [] => format!("no key sends {key};"),
        [only] => format!("only {only} sends {key}, if this keyboard has one; otherwise"),
        [rest @ .., last] => format!(
            "{} and {last} send {key}, where this keyboard has them; otherwise",
            rest.join(", ")
        ),
    };
    format!(
        "Modifier Keys remaps it: {key} now sends {destination}, and {sent_by} restore it \
         in System Settings → Keyboard → Keyboard Shortcuts → Modifier Keys"
    )
}

/// The model is optional, so a problem with it only warns. Each press decides
/// whether it delivers whole, so this doesn't judge delivery.
fn cleanup_model(loaded: Option<&(Settings, &Path)>) -> Check {
    let Some((settings, home)) = loaded else {
        return Check::warning(CLEANUP_MODEL, SETTINGS_FAILED);
    };
    let Some(target) = settings.cleanup_target() else {
        return Check::ok(CLEANUP_MODEL, "not set; cleanup uses its rules only");
    };
    let cleanup = settings.cleanup_enabled && settings.cleanup_llm_enabled;
    cleanup_check(&target, cleanup, || {
        LlmCleanup::read_prompt(home)?;
        Ok(LlmCleanup::check_ready(&target))
    })
}

fn cleanup_check(
    target: &LlmCleanupTarget,
    cleanup: bool,
    ready: impl FnOnce() -> Result<ModelCheck, LlmCleanupError>,
) -> Check {
    let model = target.model();
    if !cleanup {
        return Check::warning(
            CLEANUP_MODEL,
            format!("{model} is set, but text cleanup or its model is off, so it never runs"),
        );
    }
    let endpoint = target.provider().endpoint();
    let warning = |problem: String| {
        Check::warning(
            CLEANUP_MODEL,
            format!("{problem}; if the model fails, dictation types the rule-cleaned text"),
        )
    };
    match ready() {
        Ok(ModelCheck::Listed) => Check::ok(
            CLEANUP_MODEL,
            format!("{model} at {endpoint}; skipped for text typed while you speak"),
        ),
        Ok(ModelCheck::NotListed) => warning(format!("{endpoint} doesn't list {model}")),
        Ok(ModelCheck::Unreachable(error)) => {
            warning(format!("{endpoint} doesn't answer ({error})"))
        }
        Ok(ModelCheck::Failed(error)) => warning(format!("{endpoint} answered, but {error}")),
        Err(error) => warning(format!("{model} is set, but {error}")),
    }
}

impl Check {
    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, Status::Ok, detail)
    }

    fn warning(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, Status::Warning, detail)
    }

    fn failed(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, Status::Failed, detail)
    }

    fn new(name: &'static str, status: Status, detail: impl Into<String>) -> Self {
        Self {
            name,
            status,
            detail: detail.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use crate::audio::ReplayPace;
    use crate::audio::canonical_fixture;
    use aria_provider::ProviderError;

    use super::*;

    const RECORDING_TIMEOUT: Duration = Duration::from_secs(300);

    #[test]
    fn a_remap_names_every_key_that_sends_the_aria_key() {
        let detail = |senders: &[&str]| remap_detail("Right Option", "Caps Lock", senders);
        assert!(detail(&[]).contains(
            "Right Option now sends Caps Lock, and no key sends Right Option; restore it"
        ));
        assert!(detail(&["Right Control"]).contains(
            ", and only Right Control sends Right Option, if this keyboard has one; otherwise \
                 restore it"
        ));
        assert!(
            detail(&["Left Control", "Right Control", "Right Command"]).contains(
                ", and Left Control, Right Control and Right Command send Right Option, \
                     where this keyboard has them; otherwise restore it"
            )
        );
    }

    #[test]
    fn the_cleanup_model_warns_when_it_would_never_run_or_cannot_be_reached() {
        let target = LlmCleanupTarget::new(
            aria_settings::LocalProvider::new("http://127.0.0.1:11434/v1/chat/completions")
                .unwrap(),
            "qwen2.5:3b",
        )
        .unwrap();
        let cases = [
            (
                false,
                Ok(ModelCheck::Listed),
                Status::Warning,
                "its model is off",
            ),
            (
                true,
                Ok(ModelCheck::NotListed),
                Status::Warning,
                "doesn't list qwen2.5:3b",
            ),
            (
                true,
                Ok(ModelCheck::Unreachable(ProviderError::Transport)),
                Status::Warning,
                "doesn't answer",
            ),
            (
                true,
                Ok(ModelCheck::Failed(ProviderError::HttpStatus)),
                Status::Warning,
                "answered, but",
            ),
            (
                true,
                Err(LlmCleanupError::PromptRead),
                Status::Warning,
                "qwen2.5:3b is set, but",
            ),
            (
                true,
                Ok(ModelCheck::Listed),
                Status::Ok,
                "qwen2.5:3b at http://127.0.0.1:11434",
            ),
        ];
        for (cleanup, ready, status, detail) in cases {
            let check = cleanup_check(&target, cleanup, || ready);
            assert_eq!(check.status, status, "{detail}");
            assert!(check.detail.contains(detail), "{}", check.detail);
        }
    }

    fn replaying(path: PathBuf) -> Check {
        capture_source(
            &CaptureConfig::WavFile {
                path,
                pace: ReplayPace::Immediate,
            },
            RECORDING_TIMEOUT,
        )
    }

    #[test]
    fn a_paired_server_needs_no_local_model() {
        let home = tempfile::TempDir::new().unwrap();
        aria_daemon::pair_server_for_tests(home.path(), "https://example.test:9851");

        let check = model(&SttBackend::Server(None), &Language::ENGLISH, home.path());

        assert_eq!(check.status, Status::Ok);
        assert!(check.detail.contains("https://example.test:9851"));
    }

    #[test]
    fn the_server_without_a_pairing_fails() {
        let home = tempfile::TempDir::new().unwrap();

        let unpaired = model(&SttBackend::Server(None), &Language::ENGLISH, home.path());

        assert_eq!(unpaired.status, Status::Failed);
        assert!(unpaired.detail.contains("aria remote pair"));
    }

    #[test]
    fn a_replayed_fixture_is_reported_by_path() {
        let directory = tempfile::TempDir::new().expect("test directory should be created");

        let check = replaying(canonical_fixture(directory.path()));

        assert_eq!(check.status, Status::Ok);
        assert!(check.detail.contains("fixture.wav"));
    }

    #[test]
    fn a_missing_fixture_fails_and_says_why() {
        let check = replaying(PathBuf::from("/nonexistent/fixture.wav"));

        assert_eq!(check.status, Status::Failed);
        assert!(check.detail.contains("/nonexistent/fixture.wav"));
    }

    /// A fixture the daemon refuses must not pass here, or doctor sends the
    /// user to press a key that cannot work.
    #[test]
    fn a_fixture_other_users_can_write_is_refused() {
        let directory = tempfile::TempDir::new().expect("test directory should be created");
        let path = canonical_fixture(directory.path());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))
            .expect("test permissions should be set");

        let check = replaying(path);

        assert_eq!(check.status, Status::Failed);
    }

    #[test]
    fn a_missing_model_fails_and_says_which_backend() {
        let check = model(
            &SttBackend::Local(aria_voice::config::SttConfig::Whisper {
                model: PathBuf::from("/nonexistent/model.bin"),
            }),
            &Language::ENGLISH,
            Path::new("/nonexistent"),
        );

        assert_eq!(check.status, Status::Failed);
        assert!(check.detail.contains("whisper"));
        assert!(check.detail.contains("/nonexistent/model.bin"));
    }

    #[test]
    fn a_language_the_speech_model_cannot_write_fails() {
        let home = tempfile::tempdir().unwrap();
        let persian = SttBackend::Local(aria_voice::config::SttConfig::TinyAsr {
            model_directory: crate::setup::testing::with_tiny_asr(home.path(), "fa"),
        });
        let checked = |language: &str| model(&persian, &language.parse().unwrap(), home.path());

        for language in ["fa", "auto"] {
            assert_eq!(checked(language).status, Status::Ok, "{language}");
        }
        let check = checked("en");
        assert_eq!(check.status, Status::Failed);
        assert!(check.detail.contains("stt.language"), "{}", check.detail);
    }

    #[test]
    fn system_transcription_warns_when_the_model_names_no_language() {
        let home = tempfile::tempdir().unwrap();
        let settings = aria_settings::testing::file(
            "[transcription]\nbackend = \"tinyasr\"\nlanguage = \"fa\"\n",
        );
        let loaded = (settings, home.path().to_path_buf());
        let folder = crate::setup::testing::with_tiny_asr(home.path(), "auto");

        let check = system_transcription(Ok(&loaded));
        assert_eq!(check.status, Status::Warning);
        assert!(check.detail.contains("language.txt"), "{}", check.detail);

        fs::write(folder.join("language.txt"), "fa\n").unwrap();
        assert_eq!(system_transcription(Ok(&loaded)).status, Status::Ok);
    }

    #[test]
    fn a_missing_wake_classifier_fails_the_wake_check() {
        for backend in [WakeEngine::OpenWakeWord, WakeEngine::LiveKit] {
            let check = wake_word_model(Some(&WakeConfig::Enabled {
                backend,
                classifier: PathBuf::from("/nonexistent/wake.onnx"),
                threshold: 0.5,
            }));

            assert_eq!(check.status, Status::Failed, "{}", backend.name());
            assert!(check.detail.contains("classifier"));
            assert!(check.detail.contains("/nonexistent/wake.onnx"));
        }
    }

    /// A check with nothing to check against must not read as a failure of the
    /// thing it never looked at.
    #[test]
    fn failed_settings_leave_its_dependants_unchecked() {
        for check in [audio_capture(None), stt_model(None), wake_word_model(None)] {
            assert_eq!(check.status, Status::Warning);
            assert_eq!(check.detail, SETTINGS_FAILED);
        }
    }

    #[test]
    fn a_socket_nobody_listens_on_reports_a_stopped_daemon() {
        let directory = tempfile::TempDir::new().expect("test directory should be created");

        let check = daemon_at(&directory.path().join("daemon.sock"), None);

        assert_eq!(check.status, Status::Failed);
        assert!(check.detail.contains("not running"));
    }

    /// The daemon binds its socket before it loads a model, so for as long as
    /// that takes it accepts nothing. Reporting that as a failure sends the
    /// user to fix a daemon that is about to work.
    #[test]
    fn a_daemon_that_has_not_answered_yet_is_starting_rather_than_broken() {
        let directory = tempfile::TempDir::new().expect("test directory should be created");
        let socket = directory.path().join("daemon.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket)
            .expect("the test socket should be bound");

        let check = daemon_at(&socket, None);

        assert_eq!(check.status, Status::Warning);
        assert!(check.detail.contains("starting"));
    }

    #[test]
    fn only_a_failure_sets_the_exit_code() {
        let healthy = Report {
            checks: vec![Check::ok("a", "fine"), Check::warning("b", "noted")],
        };
        let broken = Report {
            checks: vec![Check::ok("a", "fine"), Check::failed("b", "broken")],
        };

        assert!(!healthy.has_failure());
        assert!(broken.has_failure());
    }

    #[test]
    fn offline_history_check_delegates_to_store_without_creating_files() {
        let home = tempfile::TempDir::new().unwrap();
        let dir = home.path().join(aria_voice::history::DIRECTORY);
        let db = dir.join(aria_voice::history::DB_FILE);

        let fresh = check_history_files(home.path());
        assert_eq!(fresh.status, Status::Ok);
        assert!(!dir.exists());

        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&db, b"header").unwrap();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check_history_files(home.path()).status, Status::Ok);

        let link_home = tempfile::TempDir::new().unwrap();
        let target_aria = link_home.path().join("real-aria");
        fs::create_dir(&target_aria).unwrap();
        std::os::unix::fs::symlink(&target_aria, link_home.path().join(".aria")).unwrap();
        let symlinked_parent = check_history_files(link_home.path());
        assert_eq!(symlinked_parent.status, Status::Failed);
        assert!(symlinked_parent.detail.contains("not a directory"));
    }
}
