//! Which volume a path is on, read from the kernel's mount table.
//!
//! A call into a hung network mount blocks in the kernel, past any cancel or
//! deadline. The table comes from kernel memory, so reading it touches no
//! mounted filesystem, and a path can be checked before anything opens it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;

/// Linux's own limit on the symlinks one path may pass through.
const MAX_LINKS: usize = 40;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the path is on a network volume")]
    Network,
    #[error("the path could not be read")]
    Io(#[from] io::Error),
}

/// Without the table no path can be checked, so nothing is read.
#[derive(Debug, thiserror::Error)]
#[error("the mount table could not be read")]
pub struct LoadError(#[source] io::Error);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Local,
    Network,
}

/// The mount table when it was loaded. A volume mounted later is unknown
/// to it.
#[derive(Debug)]
pub struct Mounts {
    /// Keyed by `platform::key`, so two spellings of one place match.
    points: HashMap<PathBuf, Kind>,
}

impl Mounts {
    /// Reads the table from the kernel without touching any mounted
    /// filesystem.
    pub fn load() -> Result<Self, LoadError> {
        platform::mount_points()
            .map(Self::from_points)
            .map_err(LoadError)
    }

    /// A table of a local `/` with a network volume at each of `points`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_network(points: impl IntoIterator<Item = PathBuf>) -> Self {
        let network = points.into_iter().map(|point| (point, Kind::Network));
        Self::from_points(std::iter::once((PathBuf::from("/"), Kind::Local)).chain(network))
    }

    /// `points` in mount order. A volume mounted over another hides it, so
    /// the last at a place decides its kind.
    fn from_points(points: impl IntoIterator<Item = (PathBuf, Kind)>) -> Self {
        let points = points
            .into_iter()
            .map(|(path, kind)| (platform::key(&path), kind))
            .collect();
        Self { points }
    }

    /// Whether a volume is mounted at `path`, which must be canonical. It
    /// reads only the table, so a hung volume can't stall it.
    pub fn is_mount_point(&self, path: &Path) -> bool {
        self.points.contains_key(&platform::key(path))
    }

    fn is_network(&self, path: &Path) -> bool {
        self.points.get(&platform::key(path)) == Some(&Kind::Network)
    }

    /// The canonical form of absolute `path`, as `std::fs::canonicalize`
    /// gives it. It reads one component at a time and refuses a component
    /// where a network volume is mounted before reading it. Reading the
    /// mount point would already reach the server.
    pub fn canonicalize(&self, path: &Path) -> Result<PathBuf, Error> {
        if !path.is_absolute() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let mut resolved = PathBuf::from("/");
        let mut is_folder = true;
        let mut pending = reversed(path);
        let mut links = 0;
        while let Some(name) = pending.pop() {
            if name == ".." {
                if !is_folder {
                    return Err(io::Error::from(rustix::io::Errno::NOTDIR).into());
                }
                resolved.pop();
                continue;
            }
            let next = resolved.join(&name);
            if self.is_network(&next) {
                return Err(Error::Network);
            }
            let metadata = std::fs::symlink_metadata(&next)?;
            if !metadata.is_symlink() {
                resolved = next;
                is_folder = metadata.is_dir();
                continue;
            }
            links += 1;
            if links > MAX_LINKS {
                return Err(io::Error::from(rustix::io::Errno::LOOP).into());
            }
            let target = std::fs::read_link(&next)?;
            if target.is_absolute() {
                resolved = PathBuf::from("/");
            }
            pending.extend(reversed(&target));
        }
        // Every folder on the way is local and no symlink is left, so std's
        // walk reads only what this one read. It gives each name as the
        // disk stores it, which a case-insensitive volume may not match.
        Ok(std::fs::canonicalize(&resolved)?)
    }
}

/// `path`'s names, last first, with `.` dropped and `..` kept.
fn reversed(path: &Path) -> Vec<OsString> {
    let mut names: Vec<OsString> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_os_string()),
            Component::ParentDir => Some("..".into()),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
        })
        .collect();
    names.reverse();
    names
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn canonical(path: &Path) -> PathBuf {
        path.canonicalize().unwrap()
    }

    #[test]
    fn a_local_path_canonicalizes_as_std_does() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonical(temp.path());
        std::fs::create_dir_all(root.join("real/inner")).unwrap();
        symlink(root.join("real"), root.join("absolute")).unwrap();
        symlink("real/inner", root.join("relative")).unwrap();
        symlink("absolute", root.join("chained")).unwrap();
        symlink("..", root.join("real/inner/up")).unwrap();
        let mounts = Mounts::load().unwrap();

        for path in [
            temp.path().join("absolute/inner"),
            temp.path().join("relative"),
            temp.path().join("chained/./inner/../inner"),
            temp.path().join("relative/up/inner"),
        ] {
            assert_eq!(
                mounts.canonicalize(&path).unwrap(),
                canonical(&path),
                "{path:?}"
            );
        }
    }

    #[test]
    fn a_loop_a_missing_path_and_a_file_as_a_folder_fail() {
        let temp = tempfile::tempdir().unwrap();
        symlink("second", temp.path().join("first")).unwrap();
        symlink("first", temp.path().join("second")).unwrap();
        std::fs::write(temp.path().join("notes.txt"), "").unwrap();
        let mounts = Mounts::load().unwrap();
        let errno = |path: &str| match mounts.canonicalize(&temp.path().join(path)) {
            Err(Error::Io(error)) => error.raw_os_error(),
            other => panic!("{path}: {other:?}"),
        };

        assert_eq!(errno("first"), Some(rustix::io::Errno::LOOP.raw_os_error()));
        assert_eq!(
            errno("gone/deeper"),
            Some(rustix::io::Errno::NOENT.raw_os_error())
        );
        assert_eq!(
            errno("notes.txt/.."),
            Some(rustix::io::Errno::NOTDIR.raw_os_error())
        );
    }

    #[test]
    fn a_path_through_a_network_mount_is_refused_before_it_is_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = canonical(temp.path());
        let share = root.join("share");
        symlink(&share, root.join("link")).unwrap();
        let mounts = Mounts::from_network([share.clone()]);

        for path in [share.join("missing/notes.md"), root.join("link/notes.md")] {
            assert!(
                matches!(mounts.canonicalize(&path), Err(Error::Network)),
                "{path:?}"
            );
        }
        assert!(mounts.is_mount_point(&share));
        assert!(!mounts.is_mount_point(&root));
    }

    #[test]
    fn the_volume_mounted_last_at_a_place_decides_its_kind() {
        let covered = Mounts::from_points([
            (PathBuf::from("/data"), Kind::Network),
            (PathBuf::from("/data"), Kind::Local),
        ]);
        let uncovered = Mounts::from_points([(PathBuf::from("/data"), Kind::Network)]);

        assert!(!covered.is_network(Path::new("/data")));
        assert!(uncovered.is_network(Path::new("/data")));
    }
}
