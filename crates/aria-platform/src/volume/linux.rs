use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use super::Kind;

/// gnulib's remote filesystem types (`filesystem-remote.c`), the list GNU
/// `df` uses. Linux has no flag that marks a mount local.
const REMOTE_TYPES: [&str; 30] = [
    "acfs",
    "afs",
    "autofs",
    "auristorfs",
    "cachefs",
    "ceph",
    "cifs",
    "coda",
    "fhgfs",
    "gfs",
    "gfs2",
    "gpfs",
    "ibrix",
    "lustre",
    "ncpfs",
    "netfs",
    "nfs",
    "nfs3",
    "nfs4",
    "ocfs2",
    "panfs",
    "smb",
    "smb2",
    "smb3",
    "smbfs",
    "snfs",
    "stnfs",
    "userlandfs",
    "vxfs",
    "websearchfs",
];

/// The process's mount table. The kernel writes `mountinfo` from memory,
/// so reading it asks no filesystem anything.
pub(super) fn mount_points() -> io::Result<Vec<(PathBuf, Kind)>> {
    Ok(parse(&std::fs::read("/proc/self/mountinfo")?))
}

/// Linux matches names byte for byte, so a path is its own key.
pub(super) fn key(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Each line is `id parent major:minor root mount-point options
/// [optional...] - type source super-options`.
fn parse(table: &[u8]) -> Vec<(PathBuf, Kind)> {
    table
        .split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|&byte| byte == b' ');
            let point = fields.nth(4)?;
            let mut rest = fields.skip_while(|&field| field != b"-").skip(1);
            let kind = match (rest.next()?, rest.next()?) {
                (kind, source) if is_remote(&unescaped(kind), &unescaped(source)) => Kind::Network,
                _ => Kind::Local,
            };
            Some((PathBuf::from(OsString::from_vec(unescaped(point))), kind))
        })
        .collect()
}

/// As gnulib's `ME_REMOTE`: a remote type, or a source naming a host. A
/// FUSE daemon can stall like a server, so FUSE counts as remote too, but
/// not `fuseblk`, which a local disk backs.
fn is_remote(kind: &[u8], source: &[u8]) -> bool {
    REMOTE_TYPES.iter().any(|remote| remote.as_bytes() == kind)
        || kind == b"fuse"
        || kind.starts_with(b"fuse.")
        || names_host(source)
        || source == b"-hosts"
}

/// `host:/export` or `user@host:path`, as NFS and sshfs write a source.
/// gnulib takes any colon, which also catches a drive letter (`C:\`) and a
/// list of devices (`/dev/sda:/dev/sdb`), both local.
fn names_host(source: &[u8]) -> bool {
    let Some(colon) = source.iter().position(|&byte| byte == b':') else {
        return false;
    };
    let host = &source[..colon];
    host.len() > 1 && !host.contains(&b'/') && !host.contains(&b'\\')
}

/// The kernel writes a space, tab, newline or backslash in a field as
/// `\` and three octal digits.
fn unescaped(field: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&byte, tail)) = rest.split_first() {
        let octal = tail
            .get(..3)
            .filter(|digits| digits.iter().all(|digit| (b'0'..=b'7').contains(digit)))
            .and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok());
        match octal {
            Some(value) if byte == b'\\' => {
                bytes.push(value);
                rest = &tail[3..];
            }
            _ => {
                bytes.push(byte);
                rest = tail;
            }
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_marks_shares_and_fuse_remote_and_disks_local() {
        let table = b"\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
30 22 0:40 / /mnt/team\\040share rw shared:5 - nfs4 nas:/export rw
31 22 0:41 / /mnt/office rw - cifs //server/docs rw
32 22 0:42 / /home/me/remote rw - fuse.sshfs me@host:/srv rw
33 22 0:43 / /mnt/usb rw - fuseblk /dev/sdb1 rw
34 22 0:44 / /tmp rw - tmpfs tmpfs rw
35 22 0:45 / /mnt/c rw - 9p C:\\134 rw
36 22 0:46 / /pool rw - bcachefs /dev/sdc:/dev/sdd rw
37 22 0:47 / /srv/data rw - ext4 [fe80::1]:/export rw
";

        let points = parse(table);

        assert_eq!(
            points,
            [
                (PathBuf::from("/"), Kind::Local),
                (PathBuf::from("/mnt/team share"), Kind::Network),
                (PathBuf::from("/mnt/office"), Kind::Network),
                (PathBuf::from("/home/me/remote"), Kind::Network),
                (PathBuf::from("/mnt/usb"), Kind::Local),
                (PathBuf::from("/tmp"), Kind::Local),
                (PathBuf::from("/mnt/c"), Kind::Local),
                (PathBuf::from("/pool"), Kind::Local),
                (PathBuf::from("/srv/data"), Kind::Network),
            ]
        );
    }
}
