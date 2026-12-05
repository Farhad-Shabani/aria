use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// `path` must be canonical. It is a volume root when it is the folder the
/// mount table names for its volume, under any spelling. A firmlink gives
/// `/Users/me/mnt` the spelling `/System/Volumes/Data/Users/me/mnt`. The
/// table also finds a volume that reports its parent's device, as
/// `/System/Volumes/Data` does.
pub fn is_volume_root(path: &Path) -> io::Result<bool> {
    let volume = rustix::fs::statfs(path)?;
    let root: Vec<u8> = volume
        .f_mntonname
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    let folder = std::fs::metadata(path)?;
    let mount = std::fs::metadata(Path::new(OsStr::from_bytes(&root)))?;
    Ok((folder.dev(), folder.ino()) == (mount.dev(), mount.ino()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_roots_come_from_the_mount_table() {
        for root in ["/", "/dev", "/System/Volumes/Data"] {
            assert!(is_volume_root(Path::new(root)).unwrap(), "{root}");
        }
        for folder in ["/Users", "/System/Volumes"] {
            assert!(!is_volume_root(Path::new(folder)).unwrap(), "{folder}");
        }
    }
}
