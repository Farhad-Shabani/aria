use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use aria_platform::sqlite;
use aria_primitives::private_fs::PrivateDirectoryError;
use rustix::fs::{AtFlags, Mode, OFlags};

// Earlier releases stored project names in these. A user can skip any
// release, so every start removes whatever is left.
const FILES: [&str; 6] = [
    "catalog.db",
    "catalog.db-journal",
    "catalog.db-wal",
    "catalog.db-shm",
    "catalog.db.sealing",
    "catalog.lock",
];

pub fn remove(directory: &Path) -> Result<(), sqlite::Error> {
    let directory = match open(directory) {
        Ok(directory) => directory,
        Err(sqlite::Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let mut failed = None;
    for name in FILES {
        match rustix::fs::unlinkat(&directory, name, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => {
                failed.get_or_insert(error);
            }
        }
    }
    match failed {
        None => Ok(()),
        Some(error) => Err(sqlite::Error::Io {
            action: "remove a vocabulary catalog file",
            source: error.into(),
        }),
    }
}

// The trust the dictionary gives this folder: yours, with no link at its own
// name. A link above it, as macOS has at `/var`, is no reason to leave the
// files.
fn open(directory: &Path) -> Result<File, sqlite::Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let directory = rustix::fs::open(directory, flags, Mode::empty())
        .map(File::from)
        .map_err(|error| sqlite::Error::Io {
            action: "open the vocabulary folder",
            source: error.into(),
        })?;
    let metadata = directory.metadata().map_err(|source| sqlite::Error::Io {
        action: "inspect the vocabulary folder",
        source,
    })?;
    let expected_uid = rustix::process::getuid().as_raw();
    if metadata.uid() != expected_uid {
        return Err(PrivateDirectoryError::WrongOwner {
            expected_uid,
            actual_uid: metadata.uid(),
        }
        .into());
    }
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    fn private_folder(base: &Path, name: &str) -> std::path::PathBuf {
        let folder = base.join(name);
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        folder
    }

    fn plant(folder: &Path) {
        for name in FILES {
            fs::write(folder.join(name), "").unwrap();
        }
    }

    #[test]
    fn every_catalog_file_goes_and_a_second_start_finds_none() {
        let temporary = tempfile::tempdir().unwrap();
        let folder = private_folder(temporary.path(), "vocabulary");
        plant(&folder);
        fs::write(folder.join("dictionary.txt"), "").unwrap();

        remove(&folder).unwrap();
        remove(&folder).unwrap();

        let left: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["dictionary.txt"]);
    }

    #[test]
    fn a_file_that_cannot_go_is_reported_and_the_others_go() {
        let temporary = tempfile::tempdir().unwrap();
        let folder = private_folder(temporary.path(), "vocabulary");
        plant(&folder);
        fs::remove_file(folder.join("catalog.db-journal")).unwrap();
        fs::create_dir(folder.join("catalog.db-journal")).unwrap();

        assert!(remove(&folder).is_err());

        let left: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["catalog.db-journal"]);
    }

    #[test]
    fn a_folder_under_a_symlinked_parent_has_its_catalog_removed() {
        let temporary = tempfile::tempdir().unwrap();
        let parent = temporary.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let folder = private_folder(&parent, "vocabulary");
        plant(&folder);
        let linked = temporary.path().join("linked");
        symlink(&parent, &linked).unwrap();

        remove(&linked.join("vocabulary")).unwrap();

        for name in FILES {
            assert!(!folder.join(name).exists(), "{name} was left");
        }
    }

    #[test]
    fn a_folder_others_may_read_has_its_catalog_removed() {
        let temporary = tempfile::tempdir().unwrap();
        let folder = private_folder(temporary.path(), "vocabulary");
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        plant(&folder);

        remove(&folder).unwrap();

        for name in FILES {
            assert!(!folder.join(name).exists(), "{name} was left");
        }
    }

    #[test]
    fn a_missing_folder_is_no_error() {
        let temporary = tempfile::tempdir().unwrap();

        remove(&temporary.path().canonicalize().unwrap().join("vocabulary")).unwrap();
    }

    #[test]
    fn a_symlinked_folder_has_nothing_removed_through_it() {
        let temporary = tempfile::tempdir().unwrap();
        let target = private_folder(temporary.path(), "elsewhere");
        plant(&target);
        let link = target.with_file_name("vocabulary");
        symlink(&target, &link).unwrap();

        assert!(remove(&link).is_err());

        for name in FILES {
            assert!(target.join(name).exists(), "{name} was removed");
        }
    }
}
