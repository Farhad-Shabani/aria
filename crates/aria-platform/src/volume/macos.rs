use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

use super::Kind;

/// Where the Data volume is mounted, as `key` writes it. Its folders also
/// show at `/` through firmlinks, so `/Users/me` and
/// `/System/Volumes/Data/Users/me` are one folder.
const DATA: &str = "/system/volumes/data";

/// The table's entries. One is local only when the kernel marks it so, and
/// network shares, autofs and macFUSE volumes are not.
pub(super) fn mount_points() -> io::Result<Vec<(PathBuf, Kind)>> {
    let mut entries = Vec::new();
    // As libc's `getmntinfo` does: a table that grew between the count and
    // the read fills the buffer, so it reads again with more room.
    loop {
        let room = read_table(&mut [])? + 4;
        entries.resize(room, empty_entry());
        let filled = read_table(&mut entries)?;
        if filled < room {
            entries.truncate(filled);
            break;
        }
    }
    Ok(entries
        .iter()
        .map(|entry| {
            let kind = if entry.f_flags & libc::MNT_LOCAL as u32 == 0 {
                Kind::Network
            } else {
                Kind::Local
            };
            (
                PathBuf::from(OsStr::from_bytes(&name(&entry.f_mntonname))),
                kind,
            )
        })
        .collect())
}

/// The form every spelling of `path`'s place shares. APFS and HFS+ match
/// names ignoring case and Unicode form, so this folds both. On a volume
/// formatted case-sensitive, two names may then share a key, which only
/// treats one folder more as the mount point.
pub(super) fn key(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    let folded: String = text.nfd().flat_map(char::to_lowercase).collect();
    match folded.strip_prefix(DATA) {
        Some("") => PathBuf::from("/"),
        Some(rest) if rest.starts_with('/') => PathBuf::from(rest),
        _ => PathBuf::from(folded),
    }
}

/// Fills `entries` from the kernel's cached table and returns how many it
/// filled, or with none given, how many there are. `MNT_NOWAIT` keeps it
/// from asking any filesystem for fresh numbers, so a hung one can't stall
/// it.
#[allow(
    unsafe_code,
    reason = "getfsstat has no safe binding; it writes at most the given \
              number of bytes"
)]
fn read_table(entries: &mut [libc::statfs]) -> io::Result<usize> {
    let size = libc::c_int::try_from(std::mem::size_of_val(entries))
        .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
    let pointer = if entries.is_empty() {
        std::ptr::null_mut()
    } else {
        entries.as_mut_ptr()
    };
    // SAFETY: `pointer` is null with a size of 0, or `entries`' own buffer
    // with its exact size in bytes.
    let count = unsafe { libc::getfsstat(pointer, size, libc::MNT_NOWAIT) };
    usize::try_from(count).map_err(|_| io::Error::last_os_error())
}

#[allow(unsafe_code, reason = "statfs is plain C data, valid when zeroed")]
fn empty_entry() -> libc::statfs {
    // SAFETY: every field of `statfs` is an integer or an integer array.
    unsafe { std::mem::zeroed() }
}

/// A NUL-ended name from a kernel struct.
fn name(field: &[libc::c_char]) -> Vec<u8> {
    field
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{Error, Mounts};
    use super::*;

    #[test]
    fn volume_roots_come_from_the_mount_table() {
        let mounts = Mounts::load().unwrap();

        for root in ["/", "/dev", "/System/Volumes/Data"] {
            assert!(mounts.is_mount_point(Path::new(root)), "{root}");
        }
        for folder in ["/Users", "/System/Volumes"] {
            assert!(!mounts.is_mount_point(Path::new(folder)), "{folder}");
        }
        assert!(!mounts.is_network(Path::new("/System/Volumes/Data")));
    }

    #[test]
    fn one_place_has_one_key_however_it_is_spelled() {
        for (path, same) in [
            ("/System/Volumes/Data/Users/me", "/Users/me"),
            ("/system/volumes/data", "/"),
            ("/VOLUMES/Share", "/Volumes/share"),
            ("/Volumes/Donn\u{e9}es", "/Volumes/Donne\u{301}es"),
        ] {
            assert_eq!(key(Path::new(path)), key(Path::new(same)), "{path}");
        }
        assert_ne!(
            key(Path::new("/System/Volumes/DataX/a")),
            key(Path::new("/DataX/a"))
        );
    }

    #[test]
    fn a_network_mount_is_refused_under_another_case_or_firmlink() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let share = root.join("Share");
        std::fs::create_dir(&share).unwrap();
        let data = Path::new("/System/Volumes/Data").join(root.strip_prefix("/").unwrap());
        let mounts = Mounts::from_network([data.join("Share")]);

        for path in [root.join("share/notes.md"), root.join("SHARE")] {
            assert!(
                matches!(mounts.canonicalize(&path), Err(Error::Network)),
                "{path:?}"
            );
        }
        assert!(mounts.is_mount_point(&share));
    }

    #[test]
    fn a_path_gets_the_case_the_disk_stores() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("Project")).unwrap();
        let mounts = Mounts::load().unwrap();

        assert_eq!(
            mounts.canonicalize(&root.join("project")).unwrap(),
            root.join("Project")
        );
        assert_eq!(
            mounts.canonicalize(Path::new("/tmp")).unwrap(),
            Path::new("/private/tmp")
        );
    }
}
