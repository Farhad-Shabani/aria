use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use aria_settings::config::{model_folder, models_dir};

pub(super) fn home(settings: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let path = aria_settings::default_path(home.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, settings).unwrap();
    home
}

/// Every file of a TinyASR export for `language`, empty but for its language.
pub(crate) fn with_tiny_asr(home: &Path, language: &str) -> PathBuf {
    let folder = models_dir(home).join(model_folder::TINYASR);
    fs::create_dir_all(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    for (name, text) in [
        ("encoder.onnx", ""),
        ("decoder.onnx", ""),
        ("joiner.onnx", ""),
        ("tokens.txt", ""),
        ("language.txt", language),
    ] {
        let file = folder.join(name);
        fs::write(&file, text).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    }
    folder
}
