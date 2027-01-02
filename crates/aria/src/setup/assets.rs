//! Models that come from the network.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use aria_kit::backend::{ModelDownload, Unpack};

use aria_settings::config::model_folder;

use super::download;
use super::{Outcome, SetupError};

const MODEL_DIR_MODE: u32 = 0o755;

#[derive(Debug, PartialEq, Eq)]
pub struct Asset {
    pub(super) name: &'static str,
    pub(super) title: &'static str,
    /// Whether it is fetched when nobody answers.
    pub(super) default: bool,
    /// Each engine's `MODEL`, paired with the folder under the models
    /// directory its files land in.
    pub(super) folders: &'static [(&'static str, &'static [ModelDownload])],
    /// Previous default folders and filenames, listed explicitly so cleanup
    /// leaves user files alone.
    pub(super) legacy_files: &'static [(&'static str, &'static [&'static str])],
}

impl Asset {
    /// Each file, with its destination relative to the models directory.
    pub(super) fn files(&self) -> impl Iterator<Item = (PathBuf, &'static ModelDownload)> {
        self.folders.iter().flat_map(|(folder, model)| {
            model
                .iter()
                .map(move |file| (Path::new(folder).join(file.file_name), file))
        })
    }

    /// What the transfer moves: every file, or the archive one is cut from.
    pub(super) fn total_bytes(&self) -> u64 {
        self.files().map(|(_, file)| file.bytes).sum()
    }
}

pub(super) const WHISPER: Asset = Asset {
    name: "whisper",
    title: "Whisper large-v3-turbo",
    default: true,
    folders: &[(model_folder::WHISPER, aria_stt::whisper::MODEL.files)],
    legacy_files: &[],
};

pub(super) const WHISPER_CANDLE: Asset = Asset {
    name: "whisper-candle",
    title: "Whisper tiny.en (candle)",
    default: true,
    folders: &[(
        model_folder::WHISPER_CANDLE,
        aria_stt::whisper_candle::MODEL.files,
    )],
    legacy_files: &[],
};

pub(super) const PARAKEET: Asset = Asset {
    name: "parakeet",
    title: "Parakeet TDT 0.6B",
    default: true,
    folders: &[(model_folder::PARAKEET, aria_stt::parakeet::MODEL.files)],
    legacy_files: model_folder::PARAKEET_LEGACY,
};

pub(super) const MOONSHINE: Asset = Asset {
    name: "moonshine",
    title: "Moonshine base",
    default: true,
    folders: &[(model_folder::MOONSHINE, aria_stt::moonshine::MODEL.files)],
    legacy_files: &[],
};

pub(super) const NEMOTRON: Asset = Asset {
    name: "nemotron",
    title: "Nemotron streaming 0.6B",
    default: true,
    folders: &[(model_folder::NEMOTRON, aria_stt::nemotron::MODEL.files)],
    legacy_files: &[],
};

pub(super) const COHERE: Asset = Asset {
    name: "cohere",
    title: "Cohere Transcribe 2",
    default: true,
    folders: &[(model_folder::COHERE, aria_stt::cohere::MODEL.files)],
    legacy_files: &[],
};

pub(super) const TINYASR: Asset = Asset {
    name: "tinyasr",
    title: "TinyASR Persian",
    default: true,
    folders: &[(model_folder::TINYASR, aria_stt::tinyasr::MODEL.files)],
    legacy_files: &[],
};

pub(super) const KOKORO: Asset = Asset {
    name: "kokoro",
    title: "Kokoro TTS",
    default: true,
    folders: &[(model_folder::KOKORO, aria_tts::kokoro::MODEL)],
    legacy_files: &[],
};

pub(super) const QWEN: Asset = Asset {
    name: "qwen",
    title: "Qwen3 TTS",
    default: true,
    folders: &[
        (model_folder::QWEN, aria_tts::qwen::model_files::MODEL),
        (
            model_folder::QWEN_TOKENIZER,
            aria_tts::qwen::model_files::SPEECH_TOKENIZER,
        ),
    ],
    legacy_files: &[],
};

/// The embedding model an enrollment needs. Named because setup only offers
/// to record a voice once this one is on disk.
pub(super) const SPEAKER: &str = "speaker";

/// Wanted by a feature rather than by a chosen engine: speaker
/// verification and the diarization `aria transcribe` does.
pub(super) const EXTRAS: [Asset; 2] = [
    Asset {
        name: SPEAKER,
        title: "Speaker recognition",
        default: true,
        folders: &[(model_folder::SPEAKER, aria_speaker::wespeaker::MODEL)],
        legacy_files: &[],
    },
    Asset {
        name: "segmentation",
        title: "Speaker segmentation",
        default: true,
        folders: &[(
            model_folder::SEGMENTATION,
            aria_segmentation::pyannote::MODEL,
        )],
        legacy_files: &[],
    },
];

pub(super) fn present(models: &Path, asset: &Asset) -> bool {
    asset
        .files()
        .all(|(relative, _)| models.join(relative).is_file())
}

pub(super) fn encoder_upgrade(
    models: &Path,
    asset: &Asset,
) -> Result<Option<&'static ModelDownload>, SetupError> {
    const ORIGINAL: &str = "4f04458dbde6d477c578de713e378243434b5ec86b17685a286228ce135a030f";
    const ORIGINAL_BYTES: u64 = 879_150;
    if asset.name != PARAKEET.name
        || !matches!(
            managed_folder(models, model_folder::PARAKEET)?,
            Folder::Present
        )
    {
        return Ok(None);
    }
    let Some((relative, encoder)) = asset
        .files()
        .find(|(_, file)| file.file_name == "encoder-model.onnx")
    else {
        return Ok(None);
    };
    let path = models.join(relative);
    if !metadata(&path)?.is_some_and(|info| info.is_file() && info.len() == ORIGINAL_BYTES) {
        return Ok(None);
    }
    Ok(
        aria_kit::backend::download::matches_file(&path, ORIGINAL_BYTES, ORIGINAL)?
            .then_some(encoder),
    )
}

pub(super) fn upgrade_encoder(
    models: &Path,
    asset: &Asset,
    meter: bool,
    received: &mut dyn FnMut(u64) -> Result<(), SetupError>,
) -> Result<Outcome, SetupError> {
    let Some(file) = encoder_upgrade(models, asset)? else {
        return Ok(Outcome::Present);
    };
    // A custom graph can take the original's place during the download.
    let folder = models.join(model_folder::PARAKEET);
    let staging = tempfile::tempdir_in(&folder).map_err(|source| SetupError::Io {
        action: "stage the encoder in",
        path: folder.clone(),
        source,
    })?;
    let staged = staging.path().join(file.file_name);
    download::fetch(file, &staged, meter, received)?;
    if encoder_upgrade(models, asset)?.is_none() {
        return Ok(Outcome::Present);
    }
    let dest = folder.join(file.file_name);
    fs::rename(staged, &dest).map_err(|source| SetupError::Io {
        action: "replace",
        path: dest,
        source,
    })?;
    Ok(Outcome::Downloaded)
}

pub(super) fn destination(models: &Path, asset: &Asset, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(models) else {
        return false;
    };
    asset.folders.iter().any(|&(folder, files)| {
        relative == Path::new(folder)
            || relative
                .strip_prefix(folder)
                .is_ok_and(|name| files.iter().any(|file| name == Path::new(file.file_name)))
    })
}

/// Whether any of the asset's files, finished or `.part`, is on disk.
pub(super) fn partly_present(models: &Path, asset: &Asset) -> bool {
    asset.files().any(|(relative, _)| {
        let file = models.join(relative);
        file.exists() || download::partial(&file).exists()
    })
}

pub(super) fn current_bytes(models: &Path, asset: &Asset) -> Result<Option<u64>, SetupError> {
    current_files(models, asset, count_relative)
}

pub(super) fn legacy_bytes(
    models: &Path,
    asset: &Asset,
    protected_legacy: &[PathBuf],
) -> Result<Option<u64>, SetupError> {
    legacy_files(models, asset, protected_legacy, count_relative)
}

// A failed transfer can leave an empty part that still needs removing.
pub(super) fn total(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        _ => a.or(b),
    }
}

fn count_relative(models: &Path, relative: &Path) -> Result<Option<u64>, SetupError> {
    let file = models.join(relative);
    let len = |path: &Path| metadata(path).map(|info| info.map(|info| info.len()));
    Ok(total(len(&file)?, len(&download::partial(&file))?))
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, SetupError> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(SetupError::Io {
            action: "inspect",
            path: path.to_owned(),
            source,
        }),
    }
}

/// Fetches every file of an asset. `received` gets the byte count on disk
/// so far, counted across the files, and never runs backwards; an error
/// from it ends the transfer.
pub(super) fn obtain(
    models: &Path,
    asset: &Asset,
    meter: bool,
    received: &mut dyn FnMut(u64) -> Result<(), SetupError>,
) -> Result<(), SetupError> {
    for &(folder, _) in asset.folders {
        if let Folder::Linked(path) = managed_folder(models, folder)? {
            return Err(SetupError::Io {
                action: "download through a symbolic link at",
                path,
                source: io::ErrorKind::InvalidInput.into(),
            });
        }
    }
    upgrade_encoder(models, asset, meter, received)?;
    let mut finished = 0;
    for (relative, file) in asset.files() {
        let dest = models.join(relative);
        if let Some(parent) = dest.parent() {
            // Not group-writable, whatever the umask: anyone who can write
            // the folder can swap a part for a link after its hash check.
            fs::DirBuilder::new()
                .recursive(true)
                .mode(MODEL_DIR_MODE)
                .create(parent)
                .map_err(|source| SetupError::Io {
                    action: "create",
                    path: parent.to_path_buf(),
                    source,
                })?;
        }
        let mut progress = |bytes| received(finished + bytes);
        match file.unpack {
            Unpack::Plain => download::fetch(file, &dest, meter, &mut progress)?,
            Unpack::TarBz2Member(member) => {
                download::fetch_member(file, member, &dest, meter, &mut progress)?;
            }
        }
        finished += fs::metadata(&dest)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
    }
    Ok(())
}

/// `protected_legacy` shields legacy folders only; current files are always removed.
pub(super) fn remove(
    models: &Path,
    asset: &Asset,
    protected_legacy: &[PathBuf],
) -> Result<Option<u64>, SetupError> {
    let current = current_files(models, asset, remove_relative)?;
    Ok(total(
        current,
        remove_legacy(models, asset, protected_legacy)?,
    ))
}

pub(super) fn remove_legacy(
    models: &Path,
    asset: &Asset,
    protected_legacy: &[PathBuf],
) -> Result<Option<u64>, SetupError> {
    legacy_files(models, asset, protected_legacy, remove_relative)
}

fn current_files(
    models: &Path,
    asset: &Asset,
    visit: impl Fn(&Path, &Path) -> Result<Option<u64>, SetupError>,
) -> Result<Option<u64>, SetupError> {
    let mut bytes = None;
    for &(folder, files) in asset.folders {
        if matches!(managed_folder(models, folder)?, Folder::Present) {
            for file in files {
                bytes = total(
                    bytes,
                    visit(models, &Path::new(folder).join(file.file_name))?,
                );
            }
        }
    }
    Ok(bytes)
}

fn legacy_files(
    models: &Path,
    asset: &Asset,
    protected_legacy: &[PathBuf],
    visit: impl Fn(&Path, &Path) -> Result<Option<u64>, SetupError>,
) -> Result<Option<u64>, SetupError> {
    let mut bytes = None;
    for &(folder, files) in asset.legacy_files {
        if !matches!(managed_folder(models, folder)?, Folder::Present)
            || protected_legacy
                .iter()
                .any(|path| uses_legacy_folder(models, folder, path))
        {
            continue;
        }
        for file in files {
            bytes = total(bytes, visit(models, &Path::new(folder).join(file))?);
        }
    }
    Ok(bytes)
}

enum Folder {
    Present,
    Missing,
    Linked(PathBuf),
}

fn managed_folder(models: &Path, folder: &str) -> Result<Folder, SetupError> {
    let mut path = models.to_owned();
    let mut components = Path::new(folder).iter();
    loop {
        let Some(info) = metadata(&path)? else {
            return Ok(Folder::Missing);
        };
        if info.is_symlink() {
            return Ok(Folder::Linked(path));
        }
        if !info.is_dir() {
            return Err(SetupError::Io {
                action: "inspect",
                path,
                source: io::ErrorKind::NotADirectory.into(),
            });
        }
        let Some(component) = components.next() else {
            return Ok(Folder::Present);
        };
        path.push(component);
    }
}

fn uses_legacy_folder(models: &Path, folder: &str, path: &Path) -> bool {
    let legacy_dir = models.join(folder);
    match (fs::canonicalize(&legacy_dir), fs::canonicalize(path)) {
        (Ok(dir), Ok(target)) => target.starts_with(&dir) || dir.starts_with(&target),
        _ => path.starts_with(&legacy_dir) || legacy_dir.starts_with(path),
    }
}

fn remove_relative(models: &Path, relative: &Path) -> Result<Option<u64>, SetupError> {
    let file = models.join(relative);
    let freed = total(remove_file(&file)?, remove_file(&download::partial(&file))?);
    let parents = file.ancestors().skip(1).take_while(|dir| *dir != models);
    for dir in parents {
        match fs::remove_dir(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            // Still holds the user's files, or is a link: leave it.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotADirectory
                ) =>
            {
                break;
            }
            Err(source) => {
                return Err(SetupError::Io {
                    action: "remove",
                    path: dir.to_path_buf(),
                    source,
                });
            }
        }
    }
    Ok(freed)
}

fn remove_file(path: &Path) -> Result<Option<u64>, SetupError> {
    let io_error = |source| SetupError::Io {
        action: "remove",
        path: path.to_path_buf(),
        source,
    };
    let bytes = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(source)),
    };
    fs::remove_file(path).map_err(io_error)?;
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn all() -> Vec<&'static Asset> {
        let mut assets = vec![
            &WHISPER,
            &WHISPER_CANDLE,
            &PARAKEET,
            &MOONSHINE,
            &NEMOTRON,
            &COHERE,
            &TINYASR,
            &KOKORO,
            &QWEN,
        ];
        assets.extend(EXTRAS.iter());
        assets
    }

    #[test]
    fn every_asset_lands_in_its_own_place() {
        let mut seen = HashSet::new();
        for asset in all() {
            assert!(asset.files().next().is_some(), "{}", asset.name);
            assert!(asset.total_bytes() > 0, "{}", asset.name);
            for (relative, _) in asset.files() {
                let shown = relative.display().to_string();
                assert!(
                    relative.is_relative(),
                    "{shown} must be relative to the models directory"
                );
                assert!(seen.insert(relative), "{shown} is claimed twice");
            }
        }
    }

    #[test]
    fn every_file_names_a_sha256_in_lowercase_hex() {
        for (relative, file) in all().into_iter().flat_map(|asset| asset.files()) {
            assert!(
                file.sha256.len() == 64
                    && file
                        .sha256
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                "{} has no usable SHA-256",
                relative.display()
            );
        }
    }

    #[test]
    fn an_asset_is_present_only_with_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = KOKORO.files().collect();
        let [(model, _), (voices, _)] = files.as_slice() else {
            panic!("kokoro ships a model and its voices");
        };
        fs::create_dir_all(dir.path().join(model).parent().unwrap()).unwrap();

        fs::write(dir.path().join(model), b"").unwrap();
        assert!(!present(dir.path(), &KOKORO));

        fs::write(dir.path().join(voices), b"").unwrap();
        assert!(present(dir.path(), &KOKORO));
    }

    #[test]
    fn remove_legacy_deletes_unpinned_files_and_keeps_pinned_or_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join(model_folder::PARAKEET_FP32);
        fs::create_dir_all(legacy.join("sub")).unwrap();
        fs::write(legacy.join("vocab.txt"), b"vocab").unwrap();
        fs::write(legacy.join("encoder-model.onnx"), b"enc").unwrap();
        fs::write(legacy.join("notes.txt"), b"user").unwrap();

        let via_dotdot = legacy.join("sub").join("..");
        assert_eq!(
            remove_legacy(dir.path(), &PARAKEET, &[via_dotdot]).unwrap(),
            None
        );
        assert!(legacy.join("vocab.txt").exists());

        let freed = remove_legacy(dir.path(), &PARAKEET, &[]).unwrap();
        assert_eq!(freed, Some((b"vocab".len() + b"enc".len()) as u64));
        assert!(!legacy.join("vocab.txt").exists());
        assert!(!legacy.join("encoder-model.onnx").exists());
        assert!(legacy.join("notes.txt").exists());
    }

    #[test]
    fn legacy_bytes_is_what_remove_legacy_frees() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join(model_folder::PARAKEET_FP32);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("vocab.txt"), b"vocab").unwrap();
        let part = download::partial(&legacy.join("encoder-model.onnx.data"));
        fs::write(part, b"half").unwrap();
        fs::write(legacy.join("notes.txt"), b"user").unwrap();

        assert_eq!(
            legacy_bytes(dir.path(), &PARAKEET, &[legacy]).unwrap(),
            None
        );
        let counted = legacy_bytes(dir.path(), &PARAKEET, &[]).unwrap();
        assert_eq!(counted, Some((b"vocab".len() + b"half".len()) as u64));
        assert_eq!(remove_legacy(dir.path(), &PARAKEET, &[]).unwrap(), counted);
    }

    #[test]
    fn a_linked_legacy_folder_is_neither_counted_nor_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("vocab.txt"), b"vocab").unwrap();
        let legacy = dir.path().join(model_folder::PARAKEET_FP32);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &legacy).unwrap();

        assert_eq!(legacy_bytes(dir.path(), &PARAKEET, &[]).unwrap(), None);
        assert_eq!(remove_legacy(dir.path(), &PARAKEET, &[]).unwrap(), None);
        assert!(elsewhere.path().join("vocab.txt").exists());
    }

    #[test]
    fn a_linked_parent_excludes_both_generations_from_storage_and_removal() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        for folder in [model_folder::PARAKEET, model_folder::PARAKEET_FP32] {
            let path = elsewhere.path().join(folder);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("vocab.txt"), b"user").unwrap();
        }
        std::os::unix::fs::symlink(
            elsewhere.path().join("parakeet"),
            dir.path().join("parakeet"),
        )
        .unwrap();
        assert_eq!(current_bytes(dir.path(), &PARAKEET).unwrap(), None);
        assert_eq!(legacy_bytes(dir.path(), &PARAKEET, &[]).unwrap(), None);
        assert_eq!(remove(dir.path(), &PARAKEET, &[]).unwrap(), None);
        assert!(matches!(
            obtain(dir.path(), &PARAKEET, false, &mut |_| Ok(())),
            Err(SetupError::Io { path, .. }) if path == dir.path().join("parakeet")
        ));
        for folder in [model_folder::PARAKEET, model_folder::PARAKEET_FP32] {
            assert!(elsewhere.path().join(folder).join("vocab.txt").exists());
        }
    }

    #[test]
    fn legacy_removal_reports_a_failed_directory_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-directory");
        fs::write(&file, b"").unwrap();
        assert!(matches!(
            remove_legacy(&file, &PARAKEET, &[]),
            Err(SetupError::Io { source, .. }) if source.kind() == io::ErrorKind::NotADirectory
        ));
    }
}
