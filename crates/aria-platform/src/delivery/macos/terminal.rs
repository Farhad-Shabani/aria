mod acl;
pub(super) mod cursor;
pub(super) mod proc_info;
pub(super) mod web;

use std::ffi::OsStr;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use aria_primitives::file_inspection::InspectedFile;
use aria_primitives::process::{self, Bounds, Capture, RunError};

/// The most a tmux command may print to stdout before it counts as broken,
/// and the most of its stderr that is kept.
const MAX_OUTPUT: usize = 64 * 1024;

const CLIENTS_FORMAT: &str = "#{client_pid} #{client_readonly} #{client_control_mode} \
     #{client_flags} #{pane_id} #{pane_in_mode} #{pane_input_off}";

/// A tmux client process, and the executable it runs. Commands go through
/// that executable, so they match its server.
#[derive(Clone)]
pub(super) struct Client {
    pub(super) pid: i32,
    pub(super) tmux: PathBuf,
}

impl Client {
    /// The tmux client in the foreground of `tty`, where the tab's keys go.
    /// None unless only the user, root or `admin` can change the folders
    /// above its executable, since another account could swap the file after
    /// the check.
    pub(super) fn in_front(tty: &str) -> Option<Self> {
        let device = terminal_device(tty)?;
        let (pid, tmux) = proc_info::on_terminal(device)
            .into_iter()
            .filter(|&pid| proc_info::is_foreground(pid, device))
            .filter_map(|pid| Some((pid, proc_info::executable(pid)?)))
            .find(|(_, path)| is_tmux(path))?;
        Self::trusted(pid, tmux)
    }

    fn trusted(pid: i32, tmux: PathBuf) -> Option<Self> {
        let tmux = InspectedFile::inspect(tmux)
            .and_then(InspectedFile::require_regular_file)
            .and_then(InspectedFile::require_executable)
            .and_then(InspectedFile::require_trusted)
            // The error names the executable's path, which may hold the
            // account's name.
            .inspect_err(|_| tracing::warn!("the tmux executable isn't trusted"))
            .ok()?;
        let uid = rustix::process::getuid().as_raw();
        if acl::allows_access(&tmux) || !is_guarded(&tmux, uid, Writers::Admins) {
            tracing::warn!("another account may change the tmux executable or a folder above it");
            return None;
        }
        Some(Self { pid, tmux })
    }

    pub(super) fn is_in_front(&self, tty: &str) -> bool {
        terminal_device(tty).is_some_and(|device| proc_info::is_foreground(self.pid, device))
    }

    /// The server this client is attached to, and the pane the client shows.
    /// `-L`, `-S` and `TMUX_TMPDIR` can put the socket anywhere, so every
    /// private socket the person's tmux processes listen on gets asked.
    pub(super) fn server(
        &self,
        timeout: impl Fn() -> Result<Duration, &'static str>,
        cancel: &CancelToken,
    ) -> Result<(PathBuf, i32, Shown, String), &'static str> {
        let uid = rustix::process::getuid().as_raw();
        let mut listening: Vec<(PathBuf, i32)> = proc_info::of_user(uid)
            .into_iter()
            .filter(|&pid| proc_info::executable(pid).is_some_and(|path| is_tmux(&path)))
            .flat_map(|pid| {
                proc_info::bound_sockets(pid)
                    .into_iter()
                    .filter_map(move |path| Some((private_socket(&path, uid)?, pid)))
            })
            .collect();
        listening.sort();
        listening.dedup();
        for (socket, server) in listening {
            let Some(listing) = self.look(&socket, timeout()?, cancel) else {
                continue;
            };
            if let Some(shown) = pane_of(&listing, self.pid) {
                return shown.map(|shown| (socket, server, shown, listing));
            }
        }
        Err("no tmux server lists the client")
    }

    /// The server's clients in `CLIENTS_FORMAT`, then a `tty <path>` line for
    /// each of its panes.
    pub(super) fn look(
        &self,
        socket: &Path,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Option<String> {
        let output = run_tmux(
            &self.tmux,
            socket,
            &[
                "list-clients",
                "-F",
                CLIENTS_FORMAT,
                ";",
                "list-panes",
                "-a",
                "-F",
                "tty #{pane_tty}",
            ],
            &[],
            timeout,
            cancel,
        )
        .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    // A socket that stopped being private may now lead to another account's
    // server. A server started since on the same socket numbers its panes
    // afresh, so `pane` there may be another pane. tmux prints a folder's
    // name as it is, newlines and all, so the folder is read from the pane's
    // tty instead.
    pub(super) fn pane_tty(
        &self,
        socket: &Path,
        server: i32,
        pane: &str,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<String, &'static str> {
        if !is_private_socket(socket, rustix::process::getuid().as_raw()) {
            return Err("the tmux socket is no longer private");
        }
        let output = run_tmux(
            &self.tmux,
            socket,
            &["list-panes", "-a", "-F", "#{pid} #{pane_id} #{pane_tty}"],
            &[],
            timeout,
            cancel,
        )
        .map_err(|_| "tmux did not answer")?;
        if !output.status.success() {
            return Err("tmux refused to list its panes");
        }
        listed_tty(&String::from_utf8_lossy(&output.stdout), server, pane)
    }

    /// Where the program in front in `pane` works.
    pub(super) fn pane_folder(
        &self,
        socket: &Path,
        server: i32,
        pane: &str,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<PathBuf, &'static str> {
        pane_folder_with(
            || self.pane_tty(socket, server, pane, super::time_left(deadline)?, cancel),
            tty_folder,
        )
    }
}

// The pane is listed again after the read, so a pane that closed during it
// and gave its tty to a pane working elsewhere can't pass.
fn pane_folder_with(
    mut listed: impl FnMut() -> Result<String, &'static str>,
    folder: impl FnOnce(&str) -> Result<PathBuf, &'static str>,
) -> Result<PathBuf, &'static str> {
    let tty = listed()?;
    let found = folder(&tty)?;
    if listed()? != tty {
        return Err("the pane's tty went to another pane");
    }
    Ok(found)
}

/// A tab's tty, pinned to the session that held it as the press started. A
/// closed tab's tty may go to a new tab, whose shell works elsewhere.
#[derive(Clone)]
pub(super) struct Tty {
    path: String,
    session: proc_info::Session,
}

impl Tty {
    pub(super) fn pin(path: String) -> Result<Self, &'static str> {
        let session = session_of(&path)?;
        Ok(Self { path, session })
    }

    pub(super) fn working_folder(&self) -> Result<PathBuf, &'static str> {
        let uid = rustix::process::getuid().as_raw();
        self.working_folder_with(session_of, front_program, |pid| process_folder(pid, uid))
    }

    // The press pinned no pane, since the tab had no trusted tmux client in
    // front as the press started. A tmux in front now would answer with
    // whichever pane it shows, so it is refused.
    fn working_folder_with(
        &self,
        session: impl Fn(&str) -> Result<proc_info::Session, &'static str>,
        front: impl FnOnce(&str) -> Result<(i32, PathBuf), &'static str>,
        folder: impl FnOnce(i32) -> Result<PathBuf, &'static str>,
    ) -> Result<PathBuf, &'static str> {
        let (leader, executable) = front(&self.path)?;
        if is_tmux(&executable) {
            return Err("a tmux in front of the tab has no pinned pane");
        }
        let folder = folder(leader)?;
        // Checked after the read, so a tab that closed during it can't pass.
        if session(&self.path)? != self.session {
            return Err("another session holds the tty");
        }
        Ok(folder)
    }
}

fn session_of(tty: &str) -> Result<proc_info::Session, &'static str> {
    let device = terminal_device(tty).ok_or("the tty is gone")?;
    proc_info::session(device).ok_or("the tty has no session")
}

pub(super) fn shell_folder(
    tty: &str,
    deadline: Instant,
    cancel: &CancelToken,
) -> Result<PathBuf, &'static str> {
    let (leader, executable) = front_program(tty)?;
    if !is_tmux(&executable) {
        return process_folder(leader, rustix::process::getuid().as_raw());
    }
    let client = Client::trusted(leader, executable).ok_or("the tmux executable isn't trusted")?;
    let (socket, server, shown, _) = client.server(|| super::time_left(deadline), cancel)?;
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    client.pane_folder(&socket, server, &shown.pane, deadline, cancel)
}

fn tty_folder(tty: &str) -> Result<PathBuf, &'static str> {
    let (leader, _) = front_program(tty)?;
    process_folder(leader, rustix::process::getuid().as_raw())
}

fn front_program(tty: &str) -> Result<(i32, PathBuf), &'static str> {
    let device = terminal_device(tty).ok_or("the tty is gone")?;
    let leader = proc_info::foreground_leader(device).ok_or("nothing runs in front on the tty")?;
    let executable = proc_info::executable(leader).ok_or("the program in front is unreadable")?;
    Ok((leader, executable))
}

// Another account's program would show where that account works.
fn process_folder(pid: i32, uid: u32) -> Result<PathBuf, &'static str> {
    if proc_info::owner(pid) != Some(uid) {
        return Err("another account owns the program in front");
    }
    proc_info::working_directory(pid).ok_or("the program in front has no readable folder")
}

fn listed_tty(listing: &str, server: i32, pane: &str) -> Result<String, &'static str> {
    let (answering, tty) = listing
        .lines()
        .find_map(|line| {
            let mut fields = line.split(' ');
            let answering = fields.next()?;
            (fields.next()? == pane).then(|| (answering, fields.next().unwrap_or_default()))
        })
        .ok_or("the pane is gone")?;
    if answering != server.to_string() {
        return Err("another tmux server answers on the socket");
    }
    if !tty.starts_with("/dev/") {
        return Err("tmux doesn't know the pane's tty");
    }
    Ok(tty.to_owned())
}

pub(super) fn terminal_device(tty: &str) -> Option<u32> {
    u32::try_from(std::fs::metadata(tty).ok()?.rdev()).ok()
}

fn is_tmux(path: &Path) -> bool {
    path.file_name() == Some(OsStr::new("tmux"))
}

/// The pane a tmux client shows, and whether it can take a paste now.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Shown {
    pub(super) pane: String,
    pub(super) in_mode: bool,
    pub(super) input_off: bool,
}

/// What `client` shows, from `list-clients` output in `CLIENTS_FORMAT`, if
/// the client is listed. tmux drops a read-only client's keys but not a paste
/// from another command, so a read-only client is refused. A control-mode
/// client, as iTerm2's tmux integration runs, and an `active-pane` client
/// may show another pane than tmux names. Both are refused. An older tmux
/// that leaves the fields it doesn't know empty is refused too.
pub(super) fn pane_of(listing: &str, client: i32) -> Option<Result<Shown, &'static str>> {
    let client = client.to_string();
    listing.lines().find_map(|line| {
        let mut fields = line.split(' ');
        if fields.next()? != client {
            return None;
        }
        let [readonly, control, flags, pane, in_mode, input_off] =
            std::array::from_fn(|_| fields.next().unwrap_or_default());
        let own_pane = flags.split(',').any(|flag| flag == "active-pane");
        Some(match (readonly, control) {
            ("1", _) => Err("the tmux client is read-only"),
            (_, "1") => Err("the tmux client is in control mode"),
            _ if own_pane => Err("the tmux client picks its own active pane"),
            ("0", "0")
                if pane.strip_prefix('%').is_some_and(|id| {
                    !id.is_empty() && id.len() <= 10 && id.bytes().all(|b| b.is_ascii_digit())
                }) && !in_mode.is_empty()
                    && !input_off.is_empty() =>
            {
                Ok(Shown {
                    pane: pane.to_owned(),
                    in_mode: in_mode != "0",
                    input_off: input_off == "1",
                })
            }
            _ => Err("tmux can't say which pane its client shows"),
        })
    })
}

/// `path` by its canonical path, if it's a socket private to `uid`.
fn private_socket(path: &Path, uid: u32) -> Option<PathBuf> {
    let socket = path.parent()?.canonicalize().ok()?.join(path.file_name()?);
    is_private_socket(&socket, uid).then_some(socket)
}

/// Whether `socket` is a socket `uid` owns, in folders no other account can
/// change. An account that could replace the socket, or rename a folder on
/// its way, could put in a server that receives the text.
pub(super) fn is_private_socket(socket: &Path, uid: u32) -> bool {
    let owned = std::fs::symlink_metadata(socket)
        .is_ok_and(|metadata| metadata.file_type().is_socket() && metadata.uid() == uid);
    owned && is_guarded(socket, uid, Writers::Nobody)
}

/// Who besides the user and root may write a folder that still counts as
/// safe.
#[derive(Debug, Clone, Copy)]
enum Writers {
    Nobody,
    /// Members of `admin` can become root anyway, and some package managers
    /// let them write their folders.
    Admins,
}

/// Whether only `uid`, root and `writers` can change the folders above
/// `path`, by their mode bits and by any access control list.
fn is_guarded(path: &Path, uid: u32, writers: Writers) -> bool {
    path.ancestors().skip(1).all(|folder| {
        std::fs::symlink_metadata(folder).is_ok_and(|metadata| {
            metadata.is_dir()
                && is_held(
                    (metadata.uid(), metadata.gid(), metadata.mode()),
                    uid,
                    writers,
                )
                && !acl::allows_access(folder)
        })
    })
}

/// Whether a folder with this owner, group and mode is safe. A sticky
/// folder, such as `/tmp`, lets no one move what they don't own.
fn is_held((owner, group, mode): (u32, u32, u32), uid: u32, writers: Writers) -> bool {
    const ADMIN: u32 = 80;
    let sticky = mode & 0o1000 != 0;
    let admins_allowed = matches!(writers, Writers::Admins) && group == ADMIN;
    let group_writes = mode & 0o020 != 0 && !admins_allowed;
    let others_write = mode & 0o002 != 0;
    (owner == uid || owner == 0) && (sticky || !(group_writes || others_write))
}

pub(super) fn run_tmux(
    tmux: &Path,
    socket: &Path,
    args: &[&str],
    input: &[u8],
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<Output, RunError> {
    let mut command = Command::new(tmux);
    command.env_clear().arg("-S").arg(socket).args(args);
    let bounds = Bounds {
        timeout,
        stdout: Capture::FailAbove(MAX_OUTPUT),
        stderr: Capture::KeepHead(MAX_OUTPUT),
    };
    process::run(&mut command, input, bounds, cancel)
}

#[cfg(test)]
pub(super) struct TestServer {
    pub(super) tmux: PathBuf,
    pub(super) socket: PathBuf,
    _temp: tempfile::TempDir,
}

#[cfg(test)]
impl TestServer {
    pub(super) fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let server = Self {
            tmux: std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|dir| dir.join("tmux"))
                .find(|path| path.is_file())
                .unwrap(),
            socket: temp.path().canonicalize().unwrap().join("tmux"),
            _temp: temp,
        };
        server.run(&["-f", "/dev/null", "new-session", "-d", "/bin/cat", "-u"]);
        server
    }

    pub(super) fn run(&self, args: &[&str]) -> String {
        let output = run_tmux(
            &self.tmux,
            &self.socket,
            args,
            &[],
            Duration::from_secs(3),
            &CancelToken::never(),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

#[cfg(test)]
impl Drop for TestServer {
    fn drop(&mut self) {
        let stopped = run_tmux(
            &self.tmux,
            &self.socket,
            &["kill-server"],
            &[],
            Duration::from_secs(2),
            &CancelToken::never(),
        );
        if !std::thread::panicking() {
            assert!(stopped.unwrap().status.success());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pane_comes_from_the_listed_client_that_can_take_text() {
        let shown = |in_mode, input_off| {
            Some(Ok(Shown {
                pane: "%17".to_owned(),
                in_mode,
                input_off,
            }))
        };
        let cases = [
            (
                "41 0 0 attached %3 0 0\n92 0 0 attached,focused %17 0 0\n",
                shown(false, false),
            ),
            ("92 0 0 attached %17 1 0\n", shown(true, false)),
            ("92 0 0 attached %17 0 1\n", shown(false, true)),
            (
                "92 0 0 attached %17;other 0 0\n",
                Some(Err("tmux can't say which pane its client shows")),
            ),
            ("41 0 0 attached %3 0 0\ntty /dev/ttys004\n", None),
            ("", None),
            (
                "92 1 0 attached,read-only %17 0 0\n",
                Some(Err("the tmux client is read-only")),
            ),
            (
                "92 0 1 attached,control-mode %17 0 0\n",
                Some(Err("the tmux client is in control mode")),
            ),
            (
                "92 0 0 attached,active-pane %17 0 0\n",
                Some(Err("the tmux client picks its own active pane")),
            ),
            (
                "92    %17  \n",
                Some(Err("tmux can't say which pane its client shows")),
            ),
        ];
        for (listing, expected) in cases {
            assert_eq!(pane_of(listing, 92), expected, "listing {listing:?}");
        }
    }

    #[test]
    fn only_the_executable_may_sit_in_folders_admins_can_write() {
        const UID: u32 = 501;
        const ADMIN: u32 = 80;
        const STAFF: u32 = 20;
        let homebrew = (UID, ADMIN, 0o40775);
        assert!(is_held(homebrew, UID, Writers::Admins));
        assert!(!is_held(homebrew, UID, Writers::Nobody));
        let staff = (UID, STAFF, 0o40775);
        assert!(!is_held(staff, UID, Writers::Admins));
        let tmp = (0, 0, 0o41777);
        assert!(is_held(tmp, UID, Writers::Nobody));
        let open = (UID, STAFF, 0o40777);
        assert!(!is_held(open, UID, Writers::Admins));
        let foreign = (UID + 1, STAFF, 0o40755);
        assert!(!is_held(foreign, UID, Writers::Nobody));
    }

    #[test]
    fn only_sockets_private_to_the_user_are_asked() {
        use std::os::unix::net::UnixListener;

        let uid = rustix::process::getuid().as_raw();
        let (_temp, root) = canonical_tempdir();
        let private = folder(&root, "private", 0o700).join("default");
        let sticky = folder(&root, "sticky", 0o1777).join("default");
        let open = folder(&root, "open", 0o777).join("default");
        let servers: Vec<_> = [&private, &sticky, &open]
            .into_iter()
            .map(|socket| UnixListener::bind(socket).expect("a socket"))
            .collect();
        let link = root.join("private/link");
        std::os::unix::fs::symlink(&private, &link).expect("a symlink");
        let file = root.join("private/file");
        std::fs::write(&file, "").expect("a file");
        let paths = [private.clone(), sticky.clone(), open, link, file];

        let private_to = |uid| {
            paths
                .iter()
                .filter_map(|path| private_socket(path, uid))
                .collect::<Vec<_>>()
        };
        assert_eq!(private_to(uid), vec![private, sticky]);
        assert!(private_to(uid + 1).is_empty());
        drop(servers);
    }

    #[test]
    fn a_pane_that_lost_its_tty_during_the_read_has_no_folder() {
        let folder = |_: &str| Ok(PathBuf::from("/Users/a/elsewhere"));
        let listings = |listings: [Result<&'static str, &'static str>; 2]| {
            let mut listings = listings.into_iter();
            move || listings.next().unwrap().map(str::to_owned)
        };

        assert_eq!(
            pane_folder_with(listings([Ok("/dev/ttys004"), Ok("/dev/ttys004")]), folder),
            Ok(PathBuf::from("/Users/a/elsewhere"))
        );
        assert_eq!(
            pane_folder_with(
                listings([Ok("/dev/ttys004"), Err("the pane is gone")]),
                folder
            ),
            Err("the pane is gone")
        );
        assert_eq!(
            pane_folder_with(listings([Ok("/dev/ttys004"), Ok("/dev/ttys007")]), folder),
            Err("the pane's tty went to another pane")
        );
    }

    #[test]
    fn a_pane_the_server_no_longer_lists_has_no_tty() {
        let listing = "40 %3 /dev/ttys001\n40 %17 /dev/ttys004\n40 %5 \n";

        assert_eq!(
            listed_tty(listing, 40, "%17"),
            Ok("/dev/ttys004".to_owned())
        );
        assert_eq!(listed_tty(listing, 40, "%1"), Err("the pane is gone"));
        assert_eq!(listed_tty("", 40, "%17"), Err("the pane is gone"));
        assert_eq!(
            listed_tty(listing, 40, "%5"),
            Err("tmux doesn't know the pane's tty")
        );
        assert_eq!(
            listed_tty("41 %17 /dev/ttys009\n", 40, "%17"),
            Err("another tmux server answers on the socket")
        );
    }

    /// The temporary folder sits behind macOS's `/var` symlink, and the
    /// paths these tests compare are canonical.
    fn canonical_tempdir() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("a temporary directory");
        let root = temp.path().canonicalize().expect("a canonical path");
        (temp, root)
    }

    fn folder(root: &Path, name: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let folder = root.join(name);
        std::fs::create_dir(&folder).expect("a folder");
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode))
            .expect("the folder takes the mode");
        folder
    }

    fn stub_tmux(folder: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let tmux = folder.join("tmux");
        std::fs::write(&tmux, format!("#!/bin/sh\n{script}\n")).expect("a script");
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o700))
            .expect("the script takes the mode");
        tmux
    }

    #[test]
    fn a_pane_tty_comes_only_through_a_private_socket_in_time() {
        use std::os::unix::net::UnixListener;

        let (_temp, root) = canonical_tempdir();
        let private = folder(&root, "private", 0o700);
        let open = folder(&root, "open", 0o777);
        let listing = "printf '%s\\n' '40 %17 /dev/ttys004'";
        let answering = Client {
            pid: 92,
            tmux: stub_tmux(&private, listing),
        };
        let slow = Client {
            pid: 92,
            tmux: stub_tmux(&open, &format!("/bin/sleep 2\n{listing}")),
        };
        let private = private.join("default");
        let open = open.join("default");
        let _servers =
            [&private, &open].map(|socket| UnixListener::bind(socket).expect("a socket"));
        let cancel = CancelToken::new();
        let tty = |client: &Client, socket: &Path, timeout| {
            client.pane_tty(socket, 40, "%17", timeout, &cancel)
        };

        assert_eq!(
            tty(&answering, &private, Duration::from_secs(5)),
            Ok("/dev/ttys004".to_owned())
        );
        assert_eq!(
            tty(&answering, &open, Duration::from_secs(5)),
            Err("the tmux socket is no longer private")
        );
        assert_eq!(
            tty(&slow, &private, Duration::from_millis(100)),
            Err("tmux did not answer")
        );
    }

    #[test]
    fn a_tty_another_session_holds_now_gives_no_folder() {
        let pinned = proc_info::Session {
            leader: 41,
            started: (1_700_000_000, 5),
        };
        let reopened = proc_info::Session {
            leader: 41,
            started: (1_700_000_900, 0),
        };
        let tty = Tty {
            path: "/dev/ttys004".to_owned(),
            session: pinned,
        };
        let shell = |_: &str| Ok((41, PathBuf::from("/bin/zsh")));
        let folder = |_| Ok(PathBuf::from("/Users/a/project"));

        assert_eq!(
            tty.working_folder_with(|_| Ok(pinned), shell, folder),
            Ok(PathBuf::from("/Users/a/project"))
        );
        assert_eq!(
            tty.working_folder_with(|_| Ok(reopened), shell, folder),
            Err("another session holds the tty")
        );
        assert_eq!(
            tty.working_folder_with(|_| Err("the tty has no session"), shell, folder),
            Err("the tty has no session")
        );
    }

    #[test]
    fn a_tmux_started_in_a_tab_pinned_without_it_gives_no_folder() {
        let session = proc_info::Session {
            leader: 41,
            started: (1_700_000_000, 5),
        };
        let tty = Tty {
            path: "/dev/ttys004".to_owned(),
            session,
        };
        let tmux = |_: &str| Ok((92, PathBuf::from("/opt/homebrew/bin/tmux")));

        assert_eq!(
            tty.working_folder_with(
                |_| Ok(session),
                tmux,
                |_| Ok(PathBuf::from("/Users/a/other"))
            ),
            Err("a tmux in front of the tab has no pinned pane")
        );
    }

    #[test]
    fn only_a_tmux_in_folders_other_accounts_cannot_change_is_trusted() {
        let (_temp, root) = canonical_tempdir();
        let guarded = stub_tmux(&folder(&root, "guarded", 0o700), "");
        let open = stub_tmux(&folder(&root, "open", 0o777), "");

        assert!(Client::trusted(92, guarded).is_some());
        assert!(Client::trusted(92, open).is_none());
    }

    #[test]
    fn a_program_another_account_owns_gives_no_folder() {
        let pid = i32::try_from(std::process::id()).expect("a pid");
        let uid = rustix::process::getuid().as_raw();
        let here = std::env::current_dir()
            .and_then(std::fs::canonicalize)
            .expect("a working directory");

        assert_eq!(process_folder(pid, uid), Ok(here));
        assert_eq!(
            process_folder(pid, uid + 1),
            Err("another account owns the program in front")
        );
    }
}
