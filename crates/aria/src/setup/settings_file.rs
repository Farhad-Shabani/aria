//! What Aria writes into `~/.aria/settings.toml` for setup: its three choices,
//! each a key write that keeps the rest of the file as it is.

use std::path::Path;

use aria_kit::transcription::Language;
use aria_settings::config::tts_backend;
use aria_settings::{CheckedSettings, Key, Patch, Refusal, RunsOn, SettingsFile, Written};

use super::SetupError;
use super::backends::{check_shipped_language, loads_own_model};

/// The three choices as the file carries them, whether or not setup knows
/// them. A name it does not know still belongs to the user.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Existing {
    pub stt: Option<String>,
    pub tts: Option<String>,
    pub wake: Option<bool>,
}

/// The answers, as settings.toml spells them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selections {
    pub stt: String,
    pub tts: String,
    pub wake: bool,
    /// Only a language the person just chose. `None` keeps the saved one.
    pub stt_language: Option<Language>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsWrite {
    Unchanged,
    Written,
}

/// Whether a write changes a key the daemon reads only at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestartKeys {
    Unchanged,
    Changed,
}

/// The file as setup left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Wrote {
    pub(super) change: SettingsWrite,
    /// The revision the daemon reports once it has read the file.
    pub(super) revision: u64,
}

/// What the write path made of a patch.
struct Accepted {
    revision: u64,
    restart_keys: RestartKeys,
}

impl Existing {
    pub(super) fn of(settings: &SettingsFile) -> Self {
        Self {
            stt: settings.stt.backend.clone(),
            tts: settings.tts.backend.clone(),
            wake: settings.wake.enabled,
        }
    }
}

impl Selections {
    /// Checks the answers against the file without writing, so a refused
    /// write fails before any download.
    pub(super) fn check(&self, home: &Path) -> Result<RestartKeys, SetupError> {
        let current = read(home)?;
        check(home, &self.patch(home, &current)?)
    }

    pub(super) fn write(&self, home: &Path, replaced: &Language) -> Result<Wrote, SetupError> {
        write(home, |current| {
            check_no_newer_language(current, self.stt_language.as_ref(), replaced)?;
            self.patch(home, current)
        })
    }

    /// The keys whose values change. Speech engines keep their files in their
    /// own tables.
    pub(super) fn patch(&self, home: &Path, current: &SettingsFile) -> Result<Patch, SetupError> {
        let mut patch = Patch::new();
        stt_patch(
            &mut patch,
            home,
            current,
            &self.stt,
            self.stt_language.as_ref(),
        )?;
        if current.tts.backend.as_deref() != Some(self.tts.as_str()) {
            patch.set(Key::TtsBackend, self.tts.as_str());
        }
        // The system engine takes no fallback.
        if self.tts == tts_backend::SYSTEM && current.tts.fallback.is_some() {
            patch.reset(Key::TtsFallback);
        }
        if current.wake.enabled != Some(self.wake) {
            patch.set(Key::WakeEnabled, self.wake);
        }
        Ok(patch)
    }
}

/// Changing recognition engines resets that engine's own keys, so the new
/// engine never gets the old model path. While this Mac recognizes speech,
/// refuses a change that would leave a model Aria ships with a language it
/// lacks. A pair the file already holds passes, so a rerun never fails on it.
fn stt_patch(
    patch: &mut Patch,
    home: &Path,
    current: &SettingsFile,
    engine: &str,
    language: Option<&Language>,
) -> Result<(), SetupError> {
    let saved = aria_settings::config::stt_language(&current.stt);
    let new_engine = aria_settings::config::stt_engine(&current.stt) != engine;
    let new_language = language.filter(|language| saved.as_ref() != Some(*language));
    let runs_shipped_model = new_engine || !loads_own_model(&current.stt, home);
    let runs_here = current.stt.runs_on.unwrap_or_default() == RunsOn::Local;
    if (new_engine || new_language.is_some())
        && runs_shipped_model
        && runs_here
        && let Some(language) = new_language.or(saved.as_ref())
    {
        check_shipped_language(engine, language)?;
    }
    if new_engine {
        for key in [Key::SttModel, Key::SttDevice, Key::SttInterpreter] {
            patch.reset(key);
        }
    }
    if current.stt.backend.as_deref() != Some(engine) {
        patch.set(Key::SttBackend, engine);
    }
    if let Some(language) = new_language {
        patch.set(Key::SttLanguage, language.as_str());
    }
    Ok(())
}

/// `replaced` is the language `language` was chosen over. The person can save
/// another one during a download, and that newer choice wins.
fn check_no_newer_language(
    current: &SettingsFile,
    language: Option<&Language>,
    replaced: &Language,
) -> Result<(), SetupError> {
    let saved = aria_settings::config::stt_language(&current.stt);
    if language.is_some() && saved.as_ref() != Some(replaced) && saved.as_ref() != language {
        return Err(SetupError::SettingsChanging);
    }
    Ok(())
}

fn runs_on_patch(current: &SettingsFile, runs_on: RunsOn) -> Patch {
    let mut patch = Patch::new();
    if current.stt.runs_on.unwrap_or_default() != runs_on {
        patch.set(Key::SttRunsOn, runs_on.name());
    }
    patch
}

/// Checks setting `engine` and `language` without writing, so a refused write
/// fails before any download.
pub(super) fn check_stt(
    home: &Path,
    current: &SettingsFile,
    engine: &str,
    language: Option<&Language>,
) -> Result<(), SetupError> {
    let mut patch = Patch::new();
    stt_patch(&mut patch, home, current, engine, language)?;
    check(home, &patch).map(drop)
}

/// Writes only the `stt` keys that name `engine` and `language`, so every
/// other choice stays as the file has it now.
pub(super) fn write_stt(
    home: &Path,
    engine: &str,
    language: Option<&Language>,
    replaced: &Language,
) -> Result<SettingsWrite, SetupError> {
    let wrote = write(home, |current| {
        check_no_newer_language(current, language, replaced)?;
        let mut patch = Patch::new();
        stt_patch(&mut patch, home, current, engine, language)?;
        Ok(patch)
    })?;
    Ok(wrote.change)
}

pub(super) fn check_runs_on(
    home: &Path,
    current: &SettingsFile,
    runs_on: RunsOn,
) -> Result<(), SetupError> {
    check(home, &runs_on_patch(current, runs_on)).map(drop)
}

/// Writes only `stt.runs_on`, so the local engine and its keys stay for
/// the way back.
pub(super) fn write_runs_on(home: &Path, runs_on: RunsOn) -> Result<SettingsWrite, SetupError> {
    Ok(write(home, |current| Ok(runs_on_patch(current, runs_on)))?.change)
}

fn check(home: &Path, patch: &Patch) -> Result<RestartKeys, SetupError> {
    let accepted = accepted(aria_settings::check_patch(
        &aria_settings::default_path(home),
        home,
        patch,
    )?)?;
    Ok(accepted.restart_keys)
}

fn write(
    home: &Path,
    patch: impl FnOnce(&SettingsFile) -> Result<Patch, SetupError>,
) -> Result<Wrote, SetupError> {
    let mut changed = false;
    let written =
        aria_settings::modify(&aria_settings::default_path(home), home, None, |current| {
            let patch = patch(current)?;
            changed = !patch.is_empty();
            Ok::<_, SetupError>(patch)
        })?;
    let accepted = accepted(written)?;
    Ok(Wrote {
        change: if changed {
            SettingsWrite::Written
        } else {
            SettingsWrite::Unchanged
        },
        revision: accepted.revision,
    })
}

pub(super) fn read(home: &Path) -> Result<CheckedSettings, SetupError> {
    aria_settings::load(home).map_err(SetupError::Settings)
}

fn accepted(written: Written) -> Result<Accepted, SetupError> {
    match written {
        Written::Applied(loaded) => Ok(Accepted {
            revision: loaded.revision(),
            restart_keys: RestartKeys::Unchanged,
        }),
        Written::AppliedRestartKey(loaded) => Ok(Accepted {
            revision: loaded.revision(),
            restart_keys: RestartKeys::Changed,
        }),
        Written::Refused(Refusal::FileInvalid(error) | Refusal::Invalid(error)) => {
            Err(SetupError::SettingsRefused(error))
        }
        // Setup writes against the file as it stands, with no revision, so a
        // conflict here is the file moving under the write as well.
        Written::Refused(Refusal::ChangedRecently | Refusal::Conflict { .. }) => {
            Err(SetupError::SettingsChanging)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn selections() -> Selections {
        Selections {
            stt: "parakeet".to_owned(),
            tts: "kokoro".to_owned(),
            wake: true,
            stt_language: None,
        }
    }

    fn home() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".aria")).unwrap();
        home
    }

    fn settings_path(home: &Path) -> std::path::PathBuf {
        aria_settings::default_path(home)
    }

    #[test]
    fn what_is_written_reads_back() {
        let home = home();

        let first = selections().write(home.path(), &Language::ENGLISH).unwrap();
        let read = Existing::of(&read(home.path()).unwrap());

        assert_eq!(first.change, SettingsWrite::Written);
        assert_eq!(
            read,
            Existing {
                stt: Some("parakeet".to_owned()),
                tts: Some("kokoro".to_owned()),
                wake: Some(true),
            }
        );
    }

    #[test]
    fn a_language_saved_since_the_choice_wins_over_it() {
        let home = home();
        fs::write(settings_path(home.path()), "[stt]\nlanguage = \"fr\"\n").unwrap();
        let german = Selections {
            stt_language: Some("de".parse().unwrap()),
            ..selections()
        };

        let newer = german.write(home.path(), &Language::ENGLISH);
        assert!(matches!(newer, Err(SetupError::SettingsChanging)));
        german.write(home.path(), &"fr".parse().unwrap()).unwrap();
        let saved = read(home.path()).unwrap();
        assert_eq!(saved.choices().stt_language.as_str(), "de");
    }

    #[test]
    fn setup_writes_no_assistant() {
        let home = home();

        selections().write(home.path(), &Language::ENGLISH).unwrap();

        let text = fs::read_to_string(settings_path(home.path())).unwrap();
        assert!(!text.contains("assistant"), "{text}");
    }

    #[test]
    fn a_rewrite_keeps_comments_and_other_keys() {
        let home = home();
        let hand_written = "# mine\n[assistant]\nid = \"codex\" # my pick\n";
        fs::write(settings_path(home.path()), hand_written).unwrap();

        selections().write(home.path(), &Language::ENGLISH).unwrap();

        let text = fs::read_to_string(settings_path(home.path())).unwrap();
        assert!(text.starts_with(hand_written), "{text}");
        assert_eq!(
            read(home.path()).unwrap().assistant.id.as_deref(),
            Some("codex")
        );
    }

    #[test]
    fn a_new_engine_drops_the_old_engine_paths() {
        let home = home();
        fs::write(
            settings_path(home.path()),
            "[stt]\nbackend = \"whisper\"\nmodel = \"~/w.bin\"\n\
             [tts]\nbackend = \"kokoro\"\n[tts.kokoro]\nmodel = \"~/k.onnx\"\n",
        )
        .unwrap();

        selections().write(home.path(), &Language::ENGLISH).unwrap();
        let settings = read(home.path()).unwrap();

        assert_eq!(settings.stt.model, None, "parakeet replaced whisper");
        assert!(settings.tts.kokoro.model.is_some(), "kokoro stayed");
    }

    #[test]
    fn choosing_the_system_voice_drops_the_fallback() {
        let home = home();
        fs::write(
            settings_path(home.path()),
            "[tts]\nbackend = \"kokoro\"\nfallback = \"system\"\n",
        )
        .unwrap();
        let system = Selections {
            tts: "system".to_owned(),
            ..selections()
        };

        system.check(home.path()).unwrap();
        system.write(home.path(), &Language::ENGLISH).unwrap();

        assert_eq!(read(home.path()).unwrap().tts.fallback, None);
    }

    /// No backend key means the default engine, so picking it is no switch.
    #[test]
    fn the_default_engine_keeps_its_path() {
        let home = home();
        fs::write(settings_path(home.path()), "[stt]\nmodel = \"~/tdt\"\n").unwrap();

        let default_engine = Selections {
            stt: aria_settings::config::backend::DEFAULT.to_owned(),
            ..selections()
        };
        default_engine
            .write(home.path(), &Language::ENGLISH)
            .unwrap();

        assert!(read(home.path()).unwrap().stt.model.is_some());
    }

    #[test]
    fn an_unchanged_rerun_touches_nothing() {
        let home = home();
        selections().write(home.path(), &Language::ENGLISH).unwrap();
        let written = fs::metadata(settings_path(home.path()))
            .unwrap()
            .modified()
            .unwrap();

        let again = selections().write(home.path(), &Language::ENGLISH).unwrap();

        assert_eq!(again.change, SettingsWrite::Unchanged);
        assert_eq!(
            fs::metadata(settings_path(home.path()))
                .unwrap()
                .modified()
                .unwrap(),
            written
        );
    }

    #[test]
    fn a_file_that_does_not_load_fails_the_check() {
        let home = home();
        let broken = "[tts]\nbackend = \"futuristic\"\n";
        fs::write(settings_path(home.path()), broken).unwrap();

        assert!(matches!(
            selections().check(home.path()),
            Err(SetupError::Settings(_))
        ));
        assert_eq!(
            fs::read_to_string(settings_path(home.path())).unwrap(),
            broken
        );
    }
}
