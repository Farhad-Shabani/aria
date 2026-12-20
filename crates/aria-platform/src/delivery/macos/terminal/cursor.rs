use std::collections::hash_map::RandomState;
use std::fmt::Write;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use aria_primitives::process::ChildProcess;

use super::super::time_left;
use super::{Client, is_private_socket, run_tmux};

const RED: &str = "#ff3b30";
const BUDGET: Duration = Duration::from_millis(250);
const EXPIRY: Duration = Duration::from_millis(1250);
const OWNER: &str = "@aria-recording-cursor";
const RESTORED: &[u8] = b"restored\n";
const ACTIVE: &str = "#{pid}|#{client_pid}|#{session_id}|#{window_id}|#{pane_id}|\
                      active=#{pane_active}:#{window_active}|mode=#{pane_in_mode}|\
                      off=#{pane_input_off}|dead=#{pane_dead}|\
                      same=#{==:#{client_session},#{session_name}}|\
                      #{cursor-colour}|#{@aria-recording-cursor}";

pub(in crate::delivery::macos) struct Target {
    pub(in crate::delivery::macos) client: Client,
    pub(in crate::delivery::macos) socket: PathBuf,
    pub(in crate::delivery::macos) server: i32,
    pub(in crate::delivery::macos) pane: String,
}

impl Target {
    fn run(&self, args: &[&str], deadline: Instant, cancel: &CancelToken) -> Option<Vec<u8>> {
        if cancel.is_cancelled()
            || !is_private_socket(&self.socket, rustix::process::getuid().as_raw())
        {
            return None;
        }
        let output = run_tmux(
            &self.client.tmux,
            &self.socket,
            args,
            &[],
            time_left(deadline).ok()?,
            cancel,
        )
        .ok()?;
        (output.status.success() && !cancel.is_cancelled()).then_some(output.stdout)
    }

    fn settings(&self, deadline: Instant, cancel: &CancelToken) -> Option<Vec<u8>> {
        self.run(
            &[
                "show-options",
                "-Ap",
                "-t",
                &self.pane,
                "-F",
                "#{session_id}|#{window_id}|#{option_is_parent}|#{option_value}|#{@aria-recording-cursor}",
                "cursor-colour",
            ],
            deadline,
            cancel,
        )
    }

    pub(in crate::delivery::macos) fn acquire(
        self,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Option<Lease> {
        let output = self.settings(deadline, cancel)?;
        let snapshot = Snapshot::parse(std::str::from_utf8(&output).ok()?)?;
        let mut lease = Lease {
            target: self,
            session: snapshot.session,
            window: snapshot.window,
            previous: snapshot.previous.map(str::to_owned),
            timer: None,
        };
        lease
            .arm(Some(&snapshot), deadline, cancel)
            .then_some(lease)
    }
}

pub(in crate::delivery::macos) struct Lease {
    pub(in crate::delivery::macos) target: Target,
    session: u32,
    window: u32,
    previous: Option<String>,
    timer: Option<Timer>,
}

struct Timer {
    owner: String,
    client: ChildProcess,
    reply: UnixStream,
}

impl Timer {
    fn restored(&mut self) -> bool {
        let mut reply = [0; RESTORED.len()];
        self.reply.set_nonblocking(true).is_ok()
            && self.reply.read_exact(&mut reply).is_ok()
            && reply == RESTORED
    }

    fn expire(&mut self) {
        let deadline = Instant::now() + EXPIRY + BUDGET;
        if !matches!(
            self.client.wait_until(deadline, || false),
            Ok(aria_primitives::process::WaitOutcome::Exited(status)) if status.success()
        ) {
            tracing::debug!("tmux cursor expiry unconfirmed");
        }
    }
}

impl Lease {
    pub(in crate::delivery::macos) fn track(
        &mut self,
        focused: bool,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> bool {
        if cancel.is_cancelled() {
            return false;
        }
        if !focused {
            return self.suspend();
        }
        if let Some(timer) = &mut self.timer {
            if matches!(timer.client.try_wait(), Ok(None)) {
                return self.arm(None, deadline, cancel) || self.suspend();
            }
            // A manual reset can leave exactly the same setting as expiry.
            if !timer.restored() {
                return false;
            }
            self.timer = None;
        }
        let Some(output) = self.target.settings(deadline, cancel) else {
            return !cancel.is_cancelled();
        };
        let Some(snapshot) = std::str::from_utf8(&output).ok().and_then(Snapshot::parse) else {
            return false;
        };
        if !snapshot.can_resume(self.session, self.window, self.previous.as_deref()) {
            return false;
        }
        self.arm(Some(&snapshot), deadline, cancel) || self.suspend()
    }

    fn arm(
        &mut self,
        initial: Option<&Snapshot<'_>>,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> bool {
        let pane = &self.target.pane;
        let (colour, owner) = match initial {
            Some(snapshot) => (snapshot.colour, snapshot.owner),
            None => (
                RED,
                self.timer.as_ref().expect("active lease").owner.as_str(),
            ),
        };
        let expected = format!(
            "{}|{}|${}|@{}|{pane}|active=1:1|mode=0|off=0|dead=0|same=1|{colour}|{owner}",
            self.target.server, self.target.client.pid, self.session, self.window
        );
        let guard = format!("#{{==:{ACTIVE},{}}}", expected.replace('#', "##"));
        let nonce = RandomState::new().build_hasher().finish();
        let next = match &self.previous {
            Some(colour) => format!("{nonce:016x}-p{colour}"),
            None => format!("{nonce:016x}-i"),
        };
        let mut command = format!("set-option -p -t {pane} {OWNER} '{next}'");
        if let Some(snapshot) = initial
            && colour != RED
        {
            let flags = if snapshot.inherited { "-po" } else { "-p" };
            write!(
                command,
                " ; set-option {flags} -t {pane} cursor-colour '{RED}'"
            )
            .expect("writing to a String cannot fail");
        }
        // With -b, tmux discards the timer on detach. Braces let tmux parse
        // the restore command before changing colour. -C avoids a shell.
        write!(
            command,
            " ; display-message -p active ; run-shell -d {} -C {{ {} }}",
            EXPIRY.as_secs_f64(),
            self.restore(&next)
        )
        .expect("writing to a String cannot fail");
        let Some(timer) = self.start_timer(&guard, &command, next, deadline, cancel) else {
            return false;
        };
        self.timer = Some(timer);
        !cancel.is_cancelled()
    }

    fn start_timer(
        &self,
        guard: &str,
        command: &str,
        owner: String,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Option<Timer> {
        let target = &self.target;
        if cancel.is_cancelled()
            || !is_private_socket(&target.socket, rustix::process::getuid().as_raw())
        {
            return None;
        }
        let (reader, writer) = UnixStream::pair().ok()?;
        reader
            .set_read_timeout(Some(time_left(deadline).ok()?))
            .ok()?;
        let client = ChildProcess::spawn(
            Command::new(&target.client.tmux)
                .env_clear()
                .arg("-S")
                .arg(&target.socket)
                .args(["if-shell", "-F", "-t", &target.pane, guard, command])
                .stdin(Stdio::null())
                .stdout(OwnedFd::from(writer))
                .stderr(Stdio::null()),
        )
        .ok()?;
        let mut timer = Timer {
            client,
            owner,
            reply: reader,
        };
        let mut response = [0; 7];
        if timer.reply.read_exact(&mut response).is_err() || &response != b"active\n" {
            // tmux may have changed the colour before the reply was lost.
            timer.expire();
            return None;
        }
        Some(timer)
    }

    fn restore(&self, owner: &str) -> String {
        let pane = &self.target.pane;
        let change = match &self.previous {
            Some(colour) => format!("set-option -p -t {pane} cursor-colour '{colour}'"),
            None => format!("set-option -pu -t {pane} cursor-colour"),
        };
        format!(
            "if-shell -F -t {pane} '#{{==:#{{pid}}|#{{{OWNER}}},{}|{}}}' {{ \
             set-option -pu -t {pane} {OWNER} ; \
             if-shell -F -t {pane} '#{{==:#{{cursor-colour}},{RED}}}' \
             {{ {change} ; display-message -p restored }} }}",
            self.target.server,
            owner.replace('#', "##")
        )
    }

    fn suspend(&mut self) -> bool {
        let Some(mut timer) = self.timer.take() else {
            return true;
        };
        let command = self.restore(&timer.owner);
        match self.target.run(
            &["if-shell", "-F", "1", &command],
            Instant::now() + BUDGET,
            &CancelToken::never(),
        ) {
            Some(reply) if reply == RESTORED => return true,
            None => timer.expire(),
            Some(_) => {}
        }
        // The expiry command may have restored the colour first.
        timer.restored()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.suspend();
    }
}

struct Snapshot<'a> {
    session: u32,
    window: u32,
    inherited: bool,
    colour: &'a str,
    owner: &'a str,
    previous: Option<&'a str>,
}

impl<'a> Snapshot<'a> {
    fn can_resume(&self, session: u32, window: u32, previous: Option<&str>) -> bool {
        self.session == session
            && self.window == window
            && self.owner.is_empty()
            && self.previous == previous
    }

    fn parse(output: &'a str) -> Option<Self> {
        let mut fields = output.strip_suffix('\n')?.split('|');
        let session = fields.next()?.strip_prefix('$')?.parse().ok()?;
        let window = fields.next()?.strip_prefix('@')?.parse().ok()?;
        let inherited = match fields.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let colour = fields.next()?;
        let owner = fields.next()?;
        if fields.next().is_some() || !valid_colour(colour) {
            return None;
        }
        if colour == RED && (owner.is_empty() || inherited) {
            return None;
        }
        let mut previous = (!inherited).then_some(colour);
        // A new press may take over before the previous timer fires.
        if !owner.is_empty() {
            let (nonce, saved) = owner.split_once('-')?;
            if nonce.len() != 16 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let saved = match saved {
                "i" => None,
                value => Some(
                    value
                        .strip_prefix('p')
                        .filter(|value| valid_colour(value))?,
                ),
            };
            if colour == RED {
                previous = saved;
            }
        }
        Some(Self {
            session,
            window,
            inherited,
            colour,
            owner,
            previous,
        })
    }
}

fn valid_colour(colour: &str) -> bool {
    matches!(colour, "" | "default")
        || matches!(
            colour.strip_prefix("bright").unwrap_or(colour),
            "black" | "red" | "green" | "yellow" | "blue" | "magenta" | "cyan" | "white"
        )
        || colour.strip_prefix("colour").is_some_and(|index| {
            index.len() <= 3
                && index.bytes().all(|b| b.is_ascii_digit())
                && index.parse::<u8>().is_ok()
        })
        || colour
            .strip_prefix('#')
            .is_some_and(|rgb| rgb.len() == 6 && rgb.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::super::TestServer;
    use super::*;

    #[test]
    fn a_takeover_recovers_the_original_pane_setting_not_the_recording_colour() {
        for (saved, expected) in [
            ("i", None),
            ("p", Some("")),
            ("pdefault", Some("default")),
            ("pcolour253", Some("colour253")),
            ("p#FA02FF", Some("#FA02FF")),
        ] {
            let output = format!("$2|@5|0|{RED}|0123456789abcdef-{saved}\n");
            assert_eq!(Snapshot::parse(&output).unwrap().previous, expected);
        }
        let changed = "$2|@5|0|yellow|0123456789abcdef-pblue\n";
        assert_eq!(Snapshot::parse(changed).unwrap().previous, Some("yellow"));
        assert_eq!(Snapshot::parse("$2|@5|0||\n").unwrap().previous, Some(""));
        assert_eq!(Snapshot::parse("$2|@5|1|green|\n").unwrap().previous, None);
    }

    #[test]
    fn only_the_original_unclaimed_pane_setting_allows_resuming() {
        let restored = Snapshot::parse("$2|@5|1|green|\n").unwrap();
        assert!(restored.can_resume(2, 5, None));
        assert!(!restored.can_resume(3, 5, None));
        assert!(!restored.can_resume(2, 6, None));
        assert!(!restored.can_resume(2, 5, Some("green")));
        let explicit = Snapshot::parse("$2|@5|0||\n").unwrap();
        assert!(explicit.can_resume(2, 5, Some("")));
        assert!(!explicit.can_resume(2, 5, None));
        let claimed = Snapshot::parse("$2|@5|0|#ff3b30|0123456789abcdef-i\n").unwrap();
        assert!(!claimed.can_resume(2, 5, None));
    }

    #[test]
    fn unrecognised_settings_and_format_expressions_never_become_tmux_commands() {
        for output in [
            "$2|@5|0|#ff3b30|\n",
            "$2|@5|0|red'; display 'other|\n",
            "$2|@5|0|#{pid}|\n",
            "$2|@5|0|red|\nblue\n",
            "$2|@5|0|red|foreign\n",
            "$2|@5|0|red|0123456789abcdef-p#{pid}\n",
            "$2|@5|0|red|0123456789abcdef-pblue'; display 'other\n",
            "$2|@5|0|red|0123456789abcdef-pcolour256\n",
            "$2|@5|0|red|0123456789abcdef-pinvalid\n",
        ] {
            assert!(Snapshot::parse(output).is_none(), "{output:?}");
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    impl TestServer {
        fn with_client() -> (Self, ChildProcess) {
            let test = Self::start();
            let mut command = Command::new(&test.tmux);
            command
                .env_clear()
                .arg("-S")
                .arg(&test.socket)
                .args(["-C", "attach-session", ";", "wait-for", "-S", "attached"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let client = ChildProcess::spawn(&mut command).unwrap();
            test.run(&["wait-for", "attached"]);
            (test, client)
        }

        fn cursor_target(&self) -> Target {
            let ids = self.run(&["display", "-p", "#{pid} #{client_pid}"]);
            let (server, client) = ids.trim().split_once(' ').unwrap();
            Target {
                client: Client {
                    pid: client.parse().unwrap(),
                    tmux: self.tmux.clone(),
                },
                socket: self.socket.clone(),
                server: server.parse().unwrap(),
                pane: "%0".into(),
            }
        }

        fn pane_colour(&self) -> String {
            self.run(&["show", "-pv", "-t", "%0", "cursor-colour"])
        }
    }

    #[test]
    #[ignore = "requires tmux with show-options -F and run-shell -C"]
    fn only_the_current_timer_restores_the_colour_before_recording_resumes() {
        let (test, _client) = TestServer::with_client();
        let cancel = CancelToken::never();
        test.run(&["set", "-w", "cursor-colour", "green"]);
        let mut cursor = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        let expired = cursor.restore(&cursor.timer.as_ref().unwrap().owner);
        assert!(cursor.track(true, deadline(), &cancel));
        test.run(&["if-shell", "-F", "1", &expired]);
        assert_eq!(test.pane_colour(), "#ff3b30\n");
        cursor.timer.as_mut().unwrap().expire();
        assert_eq!(test.pane_colour(), "");
        assert!(cursor.track(true, deadline(), &cancel));
        assert_eq!(
            test.run(&["display", "-p", "#{cursor_colour}"]),
            "#ff3b30\n"
        );
    }

    #[test]
    #[ignore = "requires tmux with show-options -F and run-shell -C"]
    fn the_cursor_resumes_after_copy_mode_but_yields_to_a_new_recording() {
        let (test, _client) = TestServer::with_client();
        let cancel = CancelToken::never();
        let mut first = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        test.run(&["copy-mode"]);
        assert!(first.track(false, deadline(), &cancel));
        assert_eq!(test.pane_colour(), "");
        test.run(&["send-keys", "-X", "cancel"]);
        assert!(first.track(true, deadline(), &cancel));
        assert_eq!(test.pane_colour(), "#ff3b30\n");
        let _next = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        assert!(!first.track(true, deadline(), &cancel));
        drop(first);
        assert_eq!(test.pane_colour(), "#ff3b30\n");
    }

    #[test]
    #[ignore = "requires tmux with show-options -F and run-shell -C"]
    fn only_the_original_servers_active_pane_can_show_red() {
        let (test, _client) = TestServer::with_client();
        let cancel = CancelToken::never();
        test.run(&["set", "-w", "cursor-colour", "green"]);
        let mut wrong_server = test.cursor_target();
        wrong_server.server += 1;
        assert!(wrong_server.acquire(deadline(), &cancel).is_none());
        let mut cursor = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        test.run(&["split-window", "/bin/cat", "-u"]);
        assert_eq!(test.run(&["display", "-p", "#{cursor_colour}"]), "green\n");
        assert!(cursor.track(true, deadline(), &cancel));
        assert_eq!(test.pane_colour(), "");
        drop(cursor);
        assert!(test.cursor_target().acquire(deadline(), &cancel).is_none());

        test.run(&["select-pane", "-t", "%0"]);
        test.run(&["set", "-p", "cursor-colour", ""]);
        let mut cursor = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        test.run(&["new-window", "/bin/cat", "-u"]);
        assert!(cursor.track(true, deadline(), &cancel));
        assert_eq!(test.pane_colour(), "\n");
    }

    #[test]
    #[ignore = "requires tmux with show-options -F and run-shell -C"]
    fn cancellation_restores_the_pane_setting_and_prevents_reacquisition() {
        let (test, _client) = TestServer::with_client();
        let cancel = CancelToken::new();
        test.run(&["set", "-p", "cursor-colour", "default"]);
        let mut cursor = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        cancel.cancel();
        assert!(!cursor.track(true, deadline(), &cancel));
        drop(cursor);
        assert_eq!(test.pane_colour(), "default\n");
        assert!(test.cursor_target().acquire(deadline(), &cancel).is_none());
    }

    #[test]
    #[ignore = "requires tmux with show-options -F and run-shell -C"]
    fn manual_colour_changes_win_even_when_they_match_the_original_setting() {
        let (test, _client) = TestServer::with_client();
        let cancel = CancelToken::never();
        test.run(&["set", "-w", "cursor-colour", "green"]);
        let mut inherited = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        test.run(&["set", "-pu", "cursor-colour"]);
        assert!(!inherited.track(true, deadline(), &cancel));
        assert_eq!(test.pane_colour(), "");
        drop(inherited);

        test.run(&["set", "-p", "cursor-colour", "default"]);
        let mut reset = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        test.run(&["set", "-p", "cursor-colour", "default"]);
        reset.timer.as_mut().unwrap().expire();
        assert!(!reset.track(true, deadline(), &cancel));
        drop(reset);
        assert_eq!(test.pane_colour(), "default\n");

        let mut cursor = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        test.run(&["set", "-p", "cursor-colour", "yellow"]);
        assert!(!cursor.track(true, deadline(), &cancel));
        drop(cursor);
        assert_eq!(test.pane_colour(), "yellow\n");

        let mut paused = test.cursor_target().acquire(deadline(), &cancel).unwrap();
        assert!(paused.track(false, deadline(), &cancel));
        test.run(&["set", "-p", "cursor-colour", "blue"]);
        assert!(!paused.track(true, deadline(), &cancel));
        drop(paused);
        assert_eq!(test.pane_colour(), "blue\n");
    }

    #[test]
    #[ignore = "requires tmux with show-options -F and run-shell -C"]
    fn expiry_restores_the_colour_without_a_restore_client_even_after_detach() {
        for detach in [true, false] {
            let (test, client) = TestServer::with_client();
            let cancel = CancelToken::never();
            test.run(&["set", "-p", "cursor-colour", "yellow"]);
            let mut abandoned = test.cursor_target().acquire(deadline(), &cancel).unwrap();
            assert_eq!(test.pane_colour(), "#ff3b30\n");
            if detach {
                test.run(&["detach-client", "-s", "0"]);
                drop(client);
            }
            abandoned.target.socket = test.socket.with_file_name("gone");
            drop(abandoned);
            assert_eq!(test.pane_colour(), "yellow\n");
            assert_eq!(
                test.run(&["display", "-p", "#{@aria-recording-cursor}"]),
                "\n"
            );
        }
    }
}
