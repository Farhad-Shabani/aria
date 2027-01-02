//! Lists the models setup downloads, and removes unused ones. A model
//! settings.toml loads is never removed.

use std::path::{Path, PathBuf};

use crate::primitives::user_home;
use aria_settings::CheckedSettings;
use aria_voice::config::{LoadedModel, Section};

use super::assets::{self, Asset};
use super::{
    ModelState, Outcome, SetupError, SetupEvent, Step, fetch, inspect_models, model_states,
    settings_file,
};

/// One model setup can download.
pub struct Model {
    pub name: &'static str,
    pub bytes: u64,
    pub files: ModelFiles,
    pub used_by: Vec<Section>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFiles {
    Complete,
    /// Some of its files, or an unfinished download.
    Partial,
    Absent,
    /// Settings load the engine's files from elsewhere, so setup fetches
    /// nothing, whatever the models folder holds.
    External,
}

impl ModelFiles {
    pub(super) fn of(models: &Path, asset: &Asset) -> Self {
        if assets::present(models, asset) {
            Self::Complete
        } else if assets::partly_present(models, asset) {
            Self::Partial
        } else {
            Self::Absent
        }
    }

    pub fn needs_download(self) -> bool {
        matches!(self, Self::Partial | Self::Absent)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "installed",
            Self::Partial => "partial",
            Self::Absent => "-",
            Self::External => "external",
        }
    }
}

pub fn list() -> Result<Vec<Model>, SetupError> {
    let home = user_home::resolve().map_err(SetupError::Home)?;
    let file = settings_file::read(&home)?;
    listed(&home, &file)
}

/// Fetches one model into the models folder. It writes no settings and
/// leaves the daemon running: each feature finds the model the next time it
/// loads one.
pub fn download(
    name: &str,
    transfer_meter: bool,
    observe: &mut dyn FnMut(SetupEvent) -> Result<(), SetupError>,
) -> Result<(&'static str, Outcome), SetupError> {
    let home = user_home::resolve().map_err(SetupError::Home)?;
    download_at(&home, name, transfer_meter, observe)
}

/// Under setup's lock, so a removal can't take the files mid-download.
fn download_at(
    home: &Path,
    name: &str,
    transfer_meter: bool,
    observe: &mut dyn FnMut(SetupEvent) -> Result<(), SetupError>,
) -> Result<(&'static str, Outcome), SetupError> {
    let _lock = super::lock_setup(&aria_settings::default_path(home))?;
    let file = settings_file::read(home)?;
    let (model, _) = named(home, &file, name)?;
    if model.files == ModelFiles::External {
        return Err(SetupError::ModelLoadedElsewhere { name: model.name });
    }
    model.check_export(home)?;
    if !model.can_download() {
        return Ok((model.name, Outcome::Present));
    }
    observe(SetupEvent::Started(Step::Models))?;
    let fetched = fetch(
        home,
        std::iter::once(&model),
        |_| true,
        transfer_meter,
        observe,
    )?;
    Ok(fetched
        .into_iter()
        .next()
        .unwrap_or((model.name, Outcome::Present)))
}

/// Deletes one model's files and returns the bytes freed.
pub fn remove(name: &str) -> Result<u64, SetupError> {
    let home = user_home::resolve().map_err(SetupError::Home)?;
    remove_at(&home, name)
}

/// Under setup's lock, so a run fetching a model for settings it hasn't
/// written yet can't lose the files to a removal that saw them unused.
fn remove_at(home: &Path, name: &str) -> Result<u64, SetupError> {
    let _lock = super::lock_setup(&aria_settings::default_path(home))?;
    let file = settings_file::read(home)?;
    removed(home, &file, name)
}

fn listed(home: &Path, file: &CheckedSettings) -> Result<Vec<Model>, SetupError> {
    Ok(model_states(home, file)?
        .into_iter()
        .map(|model| Model {
            name: model.name,
            bytes: model.asset.total_bytes(),
            files: model.files,
            used_by: model.used_by,
        })
        .collect())
}

fn named(
    home: &Path,
    file: &CheckedSettings,
    name: &str,
) -> Result<(ModelState, Vec<PathBuf>), SetupError> {
    let (states, loaded_paths) = inspect_models(home, file, |id, _| id == name)?;
    let model = states
        .into_iter()
        .next()
        .ok_or_else(|| SetupError::UnknownModel {
            name: name.to_owned(),
        })?;
    Ok((model, loaded_paths))
}

fn removed(home: &Path, file: &CheckedSettings, name: &str) -> Result<u64, SetupError> {
    let (model, protected_legacy) = named(home, file, name)?;
    if !model.used_by.is_empty() {
        return Err(SetupError::ModelInUse {
            name: model.name,
            sections: model.used_by,
        });
    }
    let models_dir = aria_settings::config::models_dir(home);
    assets::remove(&models_dir, model.asset, &protected_legacy)?
        .ok_or(SetupError::ModelNotInstalled { name: model.name })
}

/// The section that loads one of the asset's files, if any does.
pub(super) fn users(
    loaded: &[LoadedModel],
    targets: &[PathBuf],
    models_dir: &Path,
    asset: &assets::Asset,
) -> Vec<Section> {
    let mut sections = Vec::new();
    for (relative, _) in asset.files() {
        let file = models_dir.join(relative);
        let target = std::cell::OnceCell::new();
        for (model, path) in loaded.iter().zip(targets) {
            if !sections.contains(&model.section)
                && (file.starts_with(&model.path)
                    || target
                        .get_or_init(|| std::fs::canonicalize(&file).ok())
                        .as_ref()
                        .is_some_and(|file| file.starts_with(path)))
            {
                sections.push(model.section);
            }
        }
    }
    sections
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use aria_settings::testing::file;

    fn model(home: &Path, file: &CheckedSettings, name: &str) -> Model {
        listed(home, file)
            .unwrap()
            .into_iter()
            .find(|model| model.name == name)
            .unwrap()
    }

    fn used_by(file: &CheckedSettings, name: &str) -> Vec<Section> {
        model(Path::new("/home/someone"), file, name).used_by
    }

    /// A temporary home and the models directory inside it.
    fn home() -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let models = aria_settings::config::models_dir(home.path());
        (home, models)
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"model").unwrap();
    }

    #[test]
    fn an_empty_config_uses_the_default_models() {
        let file = file("");

        assert_eq!(
            used_by(&file, aria_settings::config::backend::DEFAULT),
            [Section::Stt, Section::SystemTranscription],
            "System transcription runs dictation's engine when it streams"
        );
        assert!(used_by(&file, "kokoro").is_empty());
        assert_eq!(used_by(&file, "speaker"), [Section::Speaker]);
        assert_eq!(used_by(&file, "segmentation"), [Section::Speaker]);
    }

    #[test]
    fn each_section_uses_the_model_of_its_engine() {
        let file = file(
            "[stt]\nbackend = \"parakeet\"\n\
             [transcription]\nbackend = \"moonshine\"\n\
             [tts]\nbackend = \"qwen\"\n",
        );

        assert_eq!(used_by(&file, "parakeet"), [Section::Stt]);
        assert_eq!(used_by(&file, "moonshine"), [Section::SystemTranscription]);
        assert_eq!(used_by(&file, "qwen"), [Section::Tts]);
        assert!(used_by(&file, "whisper").is_empty());
    }

    #[test]
    fn a_model_kept_elsewhere_leaves_the_download_unused() {
        let file = file("[stt]\nbackend = \"parakeet\"\nmodel = \"/elsewhere/tdt\"\n");

        assert!(used_by(&file, "parakeet").is_empty());
    }

    #[test]
    fn a_model_kept_elsewhere_is_external_even_with_its_files_here() {
        let (home, models) = home();
        for (relative, _) in assets::PARAKEET.files() {
            touch(&models.join(relative));
        }
        let file = file("[stt]\nbackend = \"parakeet\"\nmodel = \"/elsewhere/tdt\"\n");

        assert_eq!(
            model(home.path(), &file, "parakeet").files,
            ModelFiles::External
        );
    }

    #[test]
    fn a_configured_alias_protects_current_files_when_legacy_files_remain() {
        let (home, models) = home();
        let current = models.join(aria_settings::config::model_folder::PARAKEET);
        let legacy = models.join(aria_settings::config::model_folder::PARAKEET_FP32);
        touch(&current.join("vocab.txt"));
        touch(&legacy.join("vocab.txt"));
        let alias = home.path().join("alias");
        std::os::unix::fs::symlink(&current, &alias).unwrap();
        let settings = file(&format!(
            "[stt]\nbackend = \"parakeet\"\nmodel = \"{}\"\n",
            alias.display()
        ));
        assert!(
            model(home.path(), &settings, "parakeet")
                .used_by
                .contains(&Section::Stt)
        );
        assert!(matches!(
            removed(home.path(), &settings, "parakeet"),
            Err(SetupError::ModelInUse { .. })
        ));
        assert!(current.join("vocab.txt").exists());
    }

    #[test]
    fn storage_counts_both_managed_versions_when_settings_load_an_external_model() {
        let (home, models) = home();
        for (relative, _) in assets::PARAKEET.files() {
            touch(&models.join(relative));
        }
        touch(
            &models
                .join(aria_settings::config::model_folder::PARAKEET_FP32)
                .join("vocab.txt"),
        );
        let settings = file("[stt]\nbackend = \"parakeet\"\nmodel = \"/elsewhere/tdt\"\n");
        let (state, _) = named(home.path(), &settings, "parakeet").unwrap();
        assert_eq!(state.files, ModelFiles::External);
        assert!(state.stored_bytes.unwrap() > state.legacy_bytes);
        assert_eq!(
            state.stored_bytes,
            Some(removed(home.path(), &settings, "parakeet").unwrap())
        );
    }

    #[test]
    fn an_empty_part_is_stored_and_can_be_removed_once() {
        let (home, models) = home();
        let part = models.join("moonshine/base/tokenizer.json.part");
        fs::create_dir_all(part.parent().unwrap()).unwrap();
        fs::write(&part, []).unwrap();
        let settings = file("[stt]\nbackend = \"whisper\"\n");
        let inspect = || named(home.path(), &settings, "moonshine").unwrap().0;
        assert_eq!(inspect().stored_bytes, Some(0));
        assert_eq!(removed(home.path(), &settings, "moonshine").unwrap(), 0);
        assert!(!part.exists());
        assert_eq!(inspect().stored_bytes, None);
        assert!(matches!(
            removed(home.path(), &settings, "moonshine"),
            Err(SetupError::ModelNotInstalled { .. })
        ));
    }

    #[test]
    fn a_link_to_the_configured_external_model_never_authorizes_a_download() {
        let (home, models) = home();
        let external = home.path().join("external");
        touch(&external.join("tokenizer.json"));
        fs::create_dir_all(models.join("moonshine")).unwrap();
        std::os::unix::fs::symlink(&external, models.join("moonshine/base")).unwrap();
        fs::write(
            aria_settings::default_path(home.path()),
            format!(
                "[stt]\nbackend = \"moonshine\"\nmodel = \"{}\"\n",
                external.display()
            ),
        )
        .unwrap();
        let (result, events) = downloaded(home.path(), "moonshine");
        assert!(matches!(
            result,
            Err(SetupError::ModelLoadedElsewhere { .. })
        ));
        assert!(events.is_empty());
    }

    #[test]
    fn an_unfinished_download_lists_as_partial() {
        let (home, models) = home();
        touch(&models.join("moonshine/base/tokenizer.json.part"));
        let file = file("");

        assert_eq!(
            model(home.path(), &file, "moonshine").files,
            ModelFiles::Partial
        );
        assert_eq!(
            model(home.path(), &file, "parakeet").files,
            ModelFiles::Absent
        );
    }

    #[test]
    fn remove_deletes_the_model_and_leaves_other_files() {
        let (home, models) = home();
        let model = models.join("moonshine/base");
        for file in [
            "encoder_model.onnx",
            "decoder_model_merged.onnx",
            "tokenizer.json.part",
        ] {
            touch(&model.join(file));
        }
        touch(&models.join("parakeet/mine.onnx"));

        let freed = removed(home.path(), &file(""), "moonshine").unwrap();

        assert_eq!(freed, 3 * b"model".len() as u64);
        assert!(!models.join("moonshine").exists());
        assert!(models.join("parakeet/mine.onnx").exists());
    }

    #[test]
    fn remove_keeps_a_directory_holding_a_file_of_the_user() {
        let (home, models) = home();
        let model = models.join("moonshine/base");
        touch(&model.join("tokenizer.json"));
        touch(&model.join("notes.txt"));

        removed(home.path(), &file(""), "moonshine").unwrap();

        assert!(!model.join("tokenizer.json").exists());
        assert!(model.join("notes.txt").exists());
    }

    fn downloaded(
        home: &Path,
        name: &str,
    ) -> (Result<(&'static str, Outcome), SetupError>, Vec<SetupEvent>) {
        let mut events = Vec::new();
        let result = download_at(home, name, false, &mut |event| {
            events.push(event);
            Ok(())
        });
        (result, events)
    }

    #[test]
    fn a_model_on_disk_downloads_nothing_and_writes_no_settings() {
        let (home, models) = home();
        for (relative, file) in assets::PARAKEET.files() {
            let path = models.join(relative);
            touch(&path);
            if file.file_name == "encoder-model.onnx" {
                fs::File::create(&path).unwrap().set_len(879_150).unwrap();
            }
        }

        let (result, events) = downloaded(home.path(), "parakeet");

        assert!(matches!(result, Ok(("parakeet", Outcome::Present))));
        assert!(events.is_empty(), "{events:?}");
        assert!(!aria_settings::default_path(home.path()).exists());
    }

    #[test]
    #[ignore = "requires ARIA_TEST_PARAKEET_MODEL with the original Ultra encoder"]
    fn the_original_ultra_encoder_is_an_optional_graph_only_upgrade() {
        let original = PathBuf::from(std::env::var_os("ARIA_TEST_PARAKEET_MODEL").unwrap());
        let (home, models) = home();
        for (relative, file) in assets::PARAKEET.files() {
            let path = models.join(relative);
            touch(&path);
            if file.file_name == "encoder-model.onnx" {
                fs::copy(original.join(file.file_name), path).unwrap();
            }
        }
        let (model, _) = named(home.path(), &file(""), "parakeet").unwrap();
        assert_eq!(model.files, ModelFiles::Complete);
        assert!(model.can_download());
        assert!(!model.requires_download());
        assert!(!model.default);
        assert_eq!(model.bytes, 511_247);
        let result = fetch(
            home.path(),
            std::iter::once(&model),
            |model| model.default,
            false,
            &mut |_| panic!("declining an upgrade must stay offline"),
        )
        .unwrap();
        assert_eq!(result, [("parakeet", Outcome::Present)]);
    }

    #[test]
    fn a_saved_calls_configured_model_stays_in_use_after_a_language_change() {
        let (home, _) = home();
        let folder = super::super::testing::with_tiny_asr(home.path(), "fa");
        let settings = file("[transcription]\nbackend = \"tinyasr\"\nlanguage = \"en\"\n");
        assert!(matches!(
            removed(home.path(), &settings, "tinyasr"),
            Err(SetupError::ModelInUse { sections, .. }) if sections == [Section::SystemTranscription]
        ));
        assert!(folder.join("encoder.onnx").is_file());
    }

    #[test]
    fn a_download_neither_accepts_nor_fills_an_export_for_another_language() {
        let (home, _) = home();
        let folder = super::super::testing::with_tiny_asr(home.path(), "ar");
        let download = || {
            download_at(home.path(), "tinyasr", false, &mut |_| {
                panic!("an incompatible model must not start a transfer")
            })
        };
        assert!(matches!(download(), Err(SetupError::IncompatibleModel(_))));
        fs::remove_file(folder.join("joiner.onnx")).unwrap();
        assert!(matches!(download(), Err(SetupError::IncompatibleModel(_))));
    }

    #[test]
    fn download_refuses_a_model_it_cannot_fetch() {
        let (home, _) = home();
        let settings = aria_settings::default_path(home.path());
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            settings,
            "[stt]\nbackend = \"parakeet\"\nmodel = \"/elsewhere/tdt\"\n",
        )
        .unwrap();

        assert!(matches!(
            downloaded(home.path(), "parakeet").0,
            Err(SetupError::ModelLoadedElsewhere { name: "parakeet" })
        ));
        assert!(matches!(
            downloaded(home.path(), "gpt").0,
            Err(SetupError::UnknownModel { .. })
        ));
    }

    #[test]
    fn download_waits_for_no_setup_run() {
        let (home, _) = home();
        let _running = super::super::lock_setup(&aria_settings::default_path(home.path())).unwrap();

        assert!(matches!(
            downloaded(home.path(), "speaker").0,
            Err(SetupError::Busy)
        ));
    }

    #[test]
    fn remove_waits_for_no_setup_run() {
        let (home, _) = home();
        let _running = super::super::lock_setup(&aria_settings::default_path(home.path())).unwrap();

        assert!(matches!(
            remove_at(home.path(), "moonshine"),
            Err(SetupError::Busy)
        ));
    }

    #[test]
    fn an_explicit_pin_to_the_legacy_parakeet_folder_is_external_and_protected() {
        let (home, models) = home();
        let legacy = models.join(aria_settings::config::model_folder::PARAKEET_FP32);
        touch(&legacy.join("vocab.txt"));
        let file = file(&format!(
            "[stt]\nbackend = \"parakeet\"\nmodel = \"{}\"\n",
            legacy.display()
        ));

        let parakeet = model(home.path(), &file, "parakeet");
        assert_eq!(parakeet.files, ModelFiles::External);
        assert!(parakeet.used_by.is_empty());
        assert!(matches!(
            removed(home.path(), &file, "parakeet"),
            Err(SetupError::ModelNotInstalled { name: "parakeet" })
        ));
        assert!(legacy.join("vocab.txt").exists());
    }

    #[test]
    fn remove_reclaims_legacy_parakeet_files_when_unused() {
        let (home, models) = home();
        let legacy = models.join(aria_settings::config::model_folder::PARAKEET_FP32);
        let current = models.join(aria_settings::config::model_folder::PARAKEET);
        touch(&legacy.join("encoder-model.onnx"));
        touch(&legacy.join("vocab.txt"));
        touch(&current.join("vocab.txt"));
        let file = file("[stt]\nbackend = \"whisper\"\n");

        let freed = removed(home.path(), &file, "parakeet").unwrap();

        assert_eq!(freed, 3 * b"model".len() as u64);
        assert!(!legacy.exists());
        assert!(!current.exists());
    }

    #[test]
    fn remove_refuses_what_it_cannot_take() {
        let (home, models) = home();
        let parakeet = models
            .join(aria_settings::config::model_folder::PARAKEET)
            .join("vocab.txt");
        touch(&parakeet);
        let file = file("[stt]\nbackend = \"parakeet\"\n");
        let refused = |name| removed(home.path(), &file, name).unwrap_err();

        assert!(matches!(
            refused("parakeet"),
            SetupError::ModelInUse { sections, .. } if sections == [Section::Stt, Section::SystemTranscription]
        ));
        assert!(matches!(
            refused("speaker"),
            SetupError::ModelInUse { sections, .. } if sections == [Section::Speaker]
        ));
        assert!(matches!(
            refused("moonshine"),
            SetupError::ModelNotInstalled { .. }
        ));
        assert!(matches!(refused("gpt"), SetupError::UnknownModel { .. }));
        assert!(parakeet.exists());
    }
}
