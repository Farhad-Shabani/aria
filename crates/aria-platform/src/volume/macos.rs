use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// `path` must be canonical. It is a volume root when it is the folder the
/// mount table names for its volume, under any spelling: a firmlink gives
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
    use aria_primitives::cancel::CancelToken;
    use aria_primitives::process::{Bounds, Capture, run};
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn volume_roots_come_from_the_mount_table() {
        for root in ["/", "/dev", "/System/Volumes/Data"] {
            assert!(is_volume_root(Path::new(root)).unwrap(), "{root}");
        }
        for folder in ["/Users", "/System/Volumes"] {
            assert!(!is_volume_root(Path::new(folder)).unwrap(), "{folder}");
        }
    }

    /// Local mounts under `/Users`, as `mount` lists them. A network one
    /// could stall a test that reads it, so none is listed.
    fn local_mounts_under_users() -> Vec<PathBuf> {
        let listed = run(
            &mut std::process::Command::new("/sbin/mount"),
            b"",
            Bounds {
                timeout: Duration::from_secs(10),
                stdout: Capture::FailAbove(1024 * 1024),
                stderr: Capture::KeepHead(4096),
            },
            &CancelToken::never(),
        )
        .unwrap();
        assert!(listed.status.success());
        String::from_utf8(listed.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let (mounted, options) = line.rsplit_once(" (")?;
                let (_, at) = mounted.rsplit_once(" on ")?;
                let local = options.split(", ").any(|option| option == "local");
                (local && at.starts_with("/Users/")).then(|| PathBuf::from(at))
            })
            .collect()
    }

    #[test]
    fn a_mount_under_users_spelled_through_the_data_volume_is_a_volume_root() {
        let Some(mount) = local_mounts_under_users().into_iter().next() else {
            eprintln!("no local mount under /Users; skipped");
            return;
        };
        let spelled = Path::new("/System/Volumes/Data").join(mount.strip_prefix("/").unwrap());

        assert!(is_volume_root(&mount).unwrap());
        assert!(is_volume_root(&spelled).unwrap());
    }
}
