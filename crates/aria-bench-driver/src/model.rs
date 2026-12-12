use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelIdentity {
    pub path: PathBuf,
    pub files: Vec<ModelFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelFile {
    /// Relative to the model's path; empty when the model is one file.
    pub name: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

impl ModelIdentity {
    pub fn inspect(path: &Path) -> io::Result<Self> {
        let mut files = Vec::new();
        collect(path, Path::new(""), &mut files)?;
        files.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Self {
            path: path.to_owned(),
            files,
        })
    }
}

pub fn fingerprint_files(files: &[ModelFile]) -> String {
    let mut digest = Sha256::new();
    for file in files {
        let name = file.name.as_os_str().as_encoded_bytes();
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name);
        digest.update(file.bytes.to_le_bytes());
        digest.update(file.sha256.as_bytes());
    }
    hex(&digest.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn collect(path: &Path, name: &Path, files: &mut Vec<ModelFile>) -> io::Result<()> {
    let metadata = std::fs::metadata(path)?;
    if metadata.is_dir() {
        if std::fs::symlink_metadata(path)?.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} links to a directory", path.display()),
            ));
        }
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            collect(&entry.path(), &name.join(entry.file_name()), files)?;
        }
        return Ok(());
    }
    // Reading a FIFO can block indefinitely.
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is neither a file nor a folder", path.display()),
        ));
    }
    files.push(ModelFile {
        name: name.to_owned(),
        bytes: metadata.len(),
        sha256: sha256(path, &metadata)?,
    });
    Ok(())
}

// Avoid rereading the weights for every job.
static HASHED: LazyLock<Mutex<HashMap<Seen, String>>> = LazyLock::new(Mutex::default);

#[derive(PartialEq, Eq, Hash)]
struct Seen {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: SystemTime,
    changed: (i64, i64),
}

impl Seen {
    fn new(metadata: &Metadata) -> io::Result<Self> {
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            modified: metadata.modified()?,
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

fn sha256(path: &Path, metadata: &Metadata) -> io::Result<String> {
    let seen = Seen::new(metadata)?;
    if let Some(hash) = HASHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&seen)
    {
        return Ok(hash.clone());
    }
    let mut digest = Sha256::new();
    let mut file = File::open(path)?;
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    if Seen::new(&file.metadata()?)? != seen {
        return Err(io::Error::other(format!(
            "{} changed while hashing",
            path.display()
        )));
    }
    let hash = hex(&digest.finalize());
    HASHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(seen, hash.clone());
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use aria_kit::primitives::process::{ChildProcess, WaitOutcome};

    use super::*;

    #[test]
    fn a_special_file_is_refused_rather_than_read() {
        let model = tempfile::tempdir().unwrap();
        let fifo = model.path().join("weights.bin");
        let mut mkfifo = std::process::Command::new("mkfifo");
        mkfifo.arg(&fifo);
        let made = ChildProcess::spawn(&mut mkfifo)
            .unwrap()
            .wait_until(Instant::now() + Duration::from_secs(5), || false)
            .unwrap();
        assert!(matches!(made, WaitOutcome::Exited(status) if status.success()));

        let refused = ModelIdentity::inspect(model.path());

        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_link_to_a_directory_cannot_extend_the_model_tree() {
        let model = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), model.path().join("outside")).unwrap();

        let error = ModelIdentity::inspect(model.path()).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn replacing_a_file_with_the_same_size_and_time_changes_the_identity() {
        let directory = tempfile::tempdir().unwrap();
        let weights = directory.path().join("weights");
        let other = directory.path().join("other");
        std::fs::write(&weights, b"one").unwrap();
        let modified = weights.metadata().unwrap().modified().unwrap();
        let before = ModelIdentity::inspect(&weights).unwrap();

        std::fs::write(&other, b"two").unwrap();
        File::open(&other).unwrap().set_modified(modified).unwrap();
        std::fs::rename(other, &weights).unwrap();

        assert_eq!(weights.metadata().unwrap().modified().unwrap(), modified);
        assert_ne!(ModelIdentity::inspect(&weights).unwrap(), before);
    }

    #[test]
    fn a_rewritten_file_of_the_same_size_changes_the_identity() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("nested")).unwrap();
        let weights = directory.path().join("nested/encoder.onnx");
        std::fs::write(&weights, b"weights").unwrap();
        let modified = weights.metadata().unwrap().modified().unwrap();
        let before = ModelIdentity::inspect(directory.path()).unwrap();

        std::fs::write(&weights, b"WEIGHTS").unwrap();
        File::open(&weights)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let after = ModelIdentity::inspect(directory.path()).unwrap();

        assert_eq!(before.files[0].name, Path::new("nested/encoder.onnx"));
        assert_eq!(
            before.files[0].sha256,
            "9a129038d9a00aed0cf6a7ea059ca50a813449061ab87848cf1a13eafdf33b2c"
        );
        assert_ne!(before.files[0].sha256, after.files[0].sha256);
    }
}
