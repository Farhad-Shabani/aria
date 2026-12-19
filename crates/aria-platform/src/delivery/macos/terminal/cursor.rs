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

    pub(in crate::delivery::macos) fn acquire(
        self,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Option<Lease> {
        let output = self.run(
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
        )?;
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
}

impl Timer {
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
    pub(in crate::delivery::macos) fn renew(
        &mut self,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> bool {
        self.arm(None, deadline, cancel)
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
        // With -b, tmux queues expiry on the attached client and discards
        // it on detach. Keep the command client alive instead. Braces parse
        // the restore before the colour changes, and -C never invokes a shell.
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
        let (mut reader, writer) = UnixStream::pair().ok()?;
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
        let mut timer = Timer { client, owner };
        let mut response = [0; 7];
        if reader.read_exact(&mut response).is_err() || &response != b"active\n" {
            // A lost acknowledgement doesn't mean the colour never changed.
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
             if-shell -F -t {pane} '#{{==:#{{cursor-colour}},{RED}}}' {{ {change} }} }}",
            self.target.server,
            owner.replace('#', "##")
        )
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(mut timer) = self.timer.take() else {
            return;
        };
        let command = self.restore(&timer.owner);
        if self
            .target
            .run(
                &["if-shell", "-F", "1", &command],
                Instant::now() + BUDGET,
                &CancelToken::never(),
            )
            .is_none()
        {
            timer.expire();
        }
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

    #[test]
    #[ignore = "requires tmux with show-options -F and run-shell -C"]
    fn the_native_lease_ends_on_focus_loss_and_expires_without_a_restore_client() {
        let test = TestServer::start();
        let run = |args: &[&str]| test.run(args);
        let attach = || {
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
            run(&["wait-for", "attached"]);
            client
        };
        let client = attach();
        let server: i32 = run(&["display", "-p", "#{pid}"]).trim().parse().unwrap();
        let deadline = || Instant::now() + Duration::from_secs(2);
        let show = |server, cancel: &CancelToken| {
            let pid = run(&["display", "-p", "#{client_pid}"])
                .trim()
                .parse()
                .unwrap();
            Target {
                client: Client {
                    pid,
                    tmux: test.tmux.clone(),
                },
                socket: test.socket.clone(),
                server,
                pane: "%0".into(),
            }
            .acquire(deadline(), cancel)
        };
        let colour = || run(&["show", "-pv", "-t", "%0", "cursor-colour"]);
        let cancel = CancelToken::new();
        run(&["set", "-w", "cursor-colour", "green"]);
        assert!(show(server + 1, &cancel).is_none());
        let mut first = show(server, &cancel).unwrap();
        let expired = first.restore(&first.timer.as_ref().unwrap().owner);
        let started = Instant::now();
        assert!(first.renew(deadline(), &cancel));
        eprintln!("tmux cursor renewal: {:?}", started.elapsed());
        run(&["if-shell", "-F", "1", &expired]);
        assert_eq!(colour(), "#ff3b30\n");
        let mut next = show(server, &cancel).unwrap();
        assert!(!first.renew(deadline(), &cancel));
        drop(first);
        assert_eq!(colour(), "#ff3b30\n");
        run(&["split-window", "/bin/cat", "-u"]);
        assert_eq!(run(&["display", "-p", "#{cursor_colour}"]), "green\n");
        assert!(!next.renew(deadline(), &cancel));
        drop(next);
        assert_eq!(colour(), "");
        assert!(show(server, &cancel).is_none());
        run(&["select-pane", "-t", "%0"]);
        run(&["set", "-p", "cursor-colour", ""]);
        let mut cursor = show(server, &cancel).unwrap();
        run(&["new-window", "/bin/cat", "-u"]);
        assert!(!cursor.renew(deadline(), &cancel));
        drop(cursor);
        assert_eq!(colour(), "\n");
        run(&["select-window", "-t", "@0"]);
        run(&["set", "-p", "cursor-colour", "default"]);
        let mut cursor = show(server, &cancel).unwrap();
        cancel.cancel();
        assert!(!cursor.renew(deadline(), &cancel));
        drop(cursor);
        assert_eq!(colour(), "default\n");
        assert!(show(server, &cancel).is_none());
        let cancel = CancelToken::never();
        let mut cursor = show(server, &cancel).unwrap();
        run(&["set", "-p", "cursor-colour", "yellow"]);
        assert!(!cursor.renew(deadline(), &cancel));
        drop(cursor);
        assert_eq!(colour(), "yellow\n");

        let mut abandoned = show(server, &cancel).unwrap();
        run(&["detach-client", "-s", "0"]);
        drop(client);
        abandoned.target.socket = test.socket.with_file_name("gone");
        drop(abandoned);
        assert_eq!(colour(), "yellow\n");
        assert_eq!(run(&["display", "-p", "#{@aria-recording-cursor}"]), "\n");
        let _client = attach();
        let mut abandoned = show(server, &cancel).unwrap();
        assert_eq!(colour(), "#ff3b30\n");
        abandoned.target.socket = test.socket.with_file_name("gone");
        drop(abandoned);
        assert_eq!(colour(), "yellow\n");
        assert_eq!(run(&["display", "-p", "#{@aria-recording-cursor}"]), "\n");
    }
}
