use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use aria_platform::sqlite;
use aria_primitives::private_fs::PrivateDirectoryError;
use rustix::fs::{AtFlags, Mode, OFlags};

use crate::dictionary;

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

pub fn remove(home: &Path) -> Result<(), sqlite::Error> {
    let directory = match open(home) {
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

// Home is taken as given, links and all. Below it, no link may redirect the
// delete, so each folder opens relative to the one above it.
fn open(home: &Path) -> Result<File, sqlite::Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut folder = rustix::fs::open(home, flags, Mode::empty())
        .map(File::from)
        .map_err(|error| sqlite::Error::Io {
            action: "open the home folder",
            source: error.into(),
        })?;
    let mut metadata = check_owner(&folder)?;
    for name in Path::new(dictionary::DIRECTORY) {
        folder = rustix::fs::openat(&folder, name, flags | OFlags::NOFOLLOW, Mode::empty())
            .map(File::from)
            .map_err(|error| sqlite::Error::Io {
                action: "open the vocabulary folder",
                source: error.into(),
            })?;
        metadata = check_owner(&folder)?;
    }
    if metadata.mode() & 0o777 != 0o700 {
        return Err(sqlite::Error::DirectoryNotPrivate);
    }
    Ok(folder)
}

fn check_owner(folder: &File) -> Result<Metadata, sqlite::Error> {
    let metadata = folder.metadata().map_err(|source| sqlite::Error::Io {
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
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use super::*;

    fn vocabulary_folder(home: &Path) -> PathBuf {
        let folder = home.join(dictionary::DIRECTORY);
        fs::create_dir_all(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        folder
    }

    fn plant(folder: &Path) {
        for name in FILES {
            fs::write(folder.join(name), "").unwrap();
        }
    }

    fn left(folder: &Path) -> Vec<std::ffi::OsString> {
        fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect()
    }

    #[test]
    fn every_catalog_file_goes_and_a_second_start_finds_none() {
        let home = tempfile::tempdir().unwrap();
        let folder = vocabulary_folder(home.path());
        plant(&folder);
        fs::write(folder.join("dictionary.txt"), "").unwrap();

        remove(home.path()).unwrap();
        remove(home.path()).unwrap();

        assert_eq!(left(&folder), ["dictionary.txt"]);
    }

    #[test]
    fn a_file_that_cannot_go_is_reported_and_the_others_go() {
        let home = tempfile::tempdir().unwrap();
        let folder = vocabulary_folder(home.path());
        plant(&folder);
        fs::remove_file(folder.join("catalog.db-journal")).unwrap();
        fs::create_dir(folder.join("catalog.db-journal")).unwrap();

        assert!(remove(home.path()).is_err());

        assert_eq!(left(&folder), ["catalog.db-journal"]);
    }

    #[test]
    fn a_missing_folder_is_no_error() {
        let home = tempfile::tempdir().unwrap();

        remove(home.path()).unwrap();
        fs::create_dir(home.path().join(".aria")).unwrap();
        remove(home.path()).unwrap();
    }

    #[test]
    fn a_symlinked_aria_folder_has_nothing_removed_through_it() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let target = vocabulary_folder(elsewhere.path());
        plant(&target);
        symlink(elsewhere.path().join(".aria"), home.path().join(".aria")).unwrap();

        assert!(remove(home.path()).is_err());

        assert_eq!(left(&target).len(), FILES.len());
    }

    #[test]
    fn a_symlinked_vocabulary_folder_has_nothing_removed_through_it() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let target = vocabulary_folder(elsewhere.path());
        plant(&target);
        fs::create_dir(home.path().join(".aria")).unwrap();
        symlink(&target, home.path().join(dictionary::DIRECTORY)).unwrap();

        assert!(remove(home.path()).is_err());

        assert_eq!(left(&target).len(), FILES.len());
    }

    #[test]
    fn a_folder_others_may_read_has_nothing_removed() {
        let home = tempfile::tempdir().unwrap();
        let folder = vocabulary_folder(home.path());
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        plant(&folder);

        assert!(remove(home.path()).is_err());

        assert_eq!(left(&folder).len(), FILES.len());
    }
}
