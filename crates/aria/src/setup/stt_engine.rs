//! Sets dictation's speech-to-text engine in place: the engine's own
//! missing models, then the `stt` keys that name it. The running daemon
//! swaps the engine once it sees the write, so nothing restarts.

use std::path::Path;

use aria_settings::CheckedSettings;

use crate::primitives::user_home;

use super::backends::{Host, Stt, choices};
use super::settings_file::{self, SettingsWrite};
use super::{ModelState, Outcome, SetupError, SetupEvent, Step, fetch, inspect_models, lock_setup};

#[derive(Debug)]
pub struct SetSttEngineSummary {
    pub engine: &'static str,
    pub models: Vec<(&'static str, Outcome)>,
    pub settings: SettingsWrite,
}

pub fn set_stt_engine(
    engine: &str,
    transfer_meter: bool,
    observe: &mut dyn FnMut(SetupEvent) -> Result<(), SetupError>,
) -> Result<SetSttEngineSummary, SetupError> {
    let home = user_home::resolve().map_err(SetupError::Home)?;
    set_in(&home, &Host::probe(), engine, transfer_meter, observe)
}

/// What setting `engine` downloads: its own models not on disk yet.
/// Anything else missing stays a step of setup itself.
fn downloads(
    home: &Path,
    file: &CheckedSettings,
    engine: &str,
) -> Result<Vec<ModelState>, SetupError> {
    let (mut models, _) = inspect_models(home, file, |_, key| key == Some(engine))?;
    models.retain(ModelState::requires_download);
    Ok(models)
}

/// Fetches `engine`'s own models not on disk yet. `STEP_MODELS` starts only
/// when there is something to fetch.
pub(super) fn fetch_engine_models(
    home: &Path,
    file: &CheckedSettings,
    engine: &str,
    transfer_meter: bool,
    observe: &mut dyn FnMut(SetupEvent) -> Result<(), SetupError>,
) -> Result<Vec<(&'static str, Outcome)>, SetupError> {
    let wanted = downloads(home, file, engine)?;
    if !wanted.is_empty() {
        observe(SetupEvent::Started(Step::Models))?;
    }
    fetch(home, wanted.iter(), |_| true, transfer_meter, observe)
}

fn set_in(
    home: &Path,
    host: &Host,
    engine: &str,
    transfer_meter: bool,
    observe: &mut dyn FnMut(SetupEvent) -> Result<(), SetupError>,
) -> Result<SetSttEngineSummary, SetupError> {
    let _lock = lock_setup(&aria_settings::default_path(home))?;
    let file = settings_file::read(home)?;
    let choice = choices::<Stt>(file.stt.backend.as_deref(), host)
        .into_iter()
        .find(|choice| choice.key == engine)
        .ok_or_else(|| SetupError::UnknownEngine {
            name: engine.to_owned(),
        })?;
    if !choice.settable() {
        return Err(SetupError::NotSettable { name: choice.key });
    }
    settings_file::check_stt(home, &file, choice.key)?;
    let models = fetch_engine_models(home, &file, choice.key, transfer_meter, observe)?;

    observe(SetupEvent::Started(Step::Settings))?;
    let settings = settings_file::write_stt(home, choice.key)?;
    Ok(SetSttEngineSummary {
        engine: choice.key,
        models,
        settings,
    })
}

#[cfg(test)]
pub(super) fn with_legacy_parakeet_vocab_only(home: &Path) {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use aria_settings::config::{model_folder, models_dir};

    let legacy = models_dir(home).join(model_folder::PARAKEET_FP32);
    fs::create_dir_all(&legacy).unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755)).unwrap();
    let vocab = legacy.join("vocab.txt");
    fs::write(&vocab, b"").unwrap();
    fs::set_permissions(vocab, fs::Permissions::from_mode(0o644)).unwrap();
}

#[cfg(test)]
mod tests {
    use std::fs;

    use aria_settings::config::backend;
    use aria_settings::{Apply, Key};

    use super::super::assets;
    use super::super::testing::home;
    use super::*;

    fn with_moonshine_on_disk(home: &Path) {
        let models = aria_settings::config::models_dir(home);
        for (relative, _) in assets::MOONSHINE.files() {
            let path = models.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"").unwrap();
        }
    }

    fn set_engine(
        home: &Path,
        engine: &str,
    ) -> (Result<SetSttEngineSummary, SetupError>, Vec<SetupEvent>) {
        let mut events = Vec::new();
        let host = Host::mac();
        let result = set_in(home, &host, engine, false, &mut |event| {
            events.push(event);
            Ok(())
        });
        (result, events)
    }

    #[test]
    fn setting_an_engine_writes_only_the_stt_keys_and_keeps_every_other_choice() {
        let home = home(
            "[stt]\nbackend = \"whisper\"\nmodel = \"~/whisper\"\n\n[tts]\nbackend = \"kokoro\"\n\n[wake]\nenabled = true\n",
        );
        with_moonshine_on_disk(home.path());

        let (result, _) = set_engine(home.path(), backend::MOONSHINE);

        assert_eq!(result.unwrap().settings, SettingsWrite::Written);
        let file = settings_file::read(home.path()).unwrap();
        assert_eq!(file.stt.backend.as_deref(), Some(backend::MOONSHINE));
        assert_eq!(file.stt.model, None, "the old engine's model path goes");
        assert_eq!(file.tts.backend.as_deref(), Some("kokoro"));
        assert_eq!(file.wake.enabled, Some(true));
    }

    #[test]
    fn every_key_setting_an_engine_writes_applies_without_a_restart() {
        for key in [
            Key::SttBackend,
            Key::SttModel,
            Key::SttDevice,
            Key::SttInterpreter,
        ] {
            assert_eq!(key.apply(), Apply::Live, "{}", key.path());
        }
    }

    #[test]
    fn setting_an_engine_whose_model_is_on_disk_fetches_nothing() {
        let home = home("[stt]\nbackend = \"whisper\"\n");
        with_moonshine_on_disk(home.path());

        let (result, events) = set_engine(home.path(), backend::MOONSHINE);

        assert!(result.unwrap().models.is_empty());
        assert!(matches!(
            events.as_slice(),
            [SetupEvent::Started(Step::Settings)]
        ));
    }

    #[test]
    fn an_invalid_voice_folder_does_not_block_switching_recognition_engines() {
        let home = home("[stt]\nbackend = \"whisper\"\n");
        with_moonshine_on_disk(home.path());
        let models = aria_settings::config::models_dir(home.path());
        fs::write(models.join("kokoro"), b"not a directory").unwrap();

        let (result, _) = set_engine(home.path(), backend::MOONSHINE);
        assert_eq!(result.unwrap().settings, SettingsWrite::Written);
    }

    #[test]
    fn switching_to_parakeet_with_only_the_legacy_vocab_fetches_before_the_write() {
        let settings = "[stt]\nbackend = \"whisper\"\n";
        let home = home(settings);
        with_legacy_parakeet_vocab_only(home.path());
        let mut events = Vec::new();

        let result = set_in(
            home.path(),
            &Host::mac(),
            backend::PARAKEET,
            false,
            &mut |event| {
                events.push(event);
                Err(SetupError::Invalid("stop before the download"))
            },
        );

        assert!(result.is_err());
        assert!(matches!(
            events.as_slice(),
            [SetupEvent::Started(Step::Models)]
        ));
        assert_eq!(
            fs::read_to_string(aria_settings::default_path(home.path())).unwrap(),
            settings
        );
    }

    #[test]
    fn an_engine_that_cant_be_set_in_place_is_refused_before_anything_changes() {
        let settings = "[stt]\nbackend = \"whisper\"\n";
        let home = home(settings);

        let (fetches_its_own, events) = set_engine(home.path(), backend::PARAKEET_MLX);
        let (server, _) = set_engine(home.path(), backend::SERVER);

        assert!(matches!(
            fetches_its_own,
            Err(SetupError::NotSettable { .. })
        ));
        assert!(matches!(server, Err(SetupError::UnknownEngine { .. })));
        assert!(events.is_empty());
        assert_eq!(
            fs::read_to_string(aria_settings::default_path(home.path())).unwrap(),
            settings
        );
    }

    #[test]
    fn only_the_engines_own_missing_models_download() {
        let mac = home("");
        with_moonshine_on_disk(mac.path());
        let file = settings_file::read(mac.path()).unwrap();
        let names = |engine| {
            downloads(mac.path(), &file, engine)
                .unwrap()
                .into_iter()
                .map(|model| model.name)
                .collect::<Vec<_>>()
        };

        assert!(names(backend::MOONSHINE).is_empty());
        assert_eq!(names(backend::NEMOTRON), ["nemotron"]);

        let elsewhere = home("[stt]\nbackend = \"nemotron\"\nmodel = \"/elsewhere/nemotron\"\n");
        let file = settings_file::read(elsewhere.path()).unwrap();
        assert!(
            downloads(elsewhere.path(), &file, backend::NEMOTRON)
                .unwrap()
                .is_empty()
        );
    }
}
