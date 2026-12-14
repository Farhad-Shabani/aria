//! Codex signs in through `codex app-server` on stdio: JSON-RPC without the
//! `jsonrpc` field, one message per line. Its login neither opens a browser
//! nor signs the current account out first, unlike `codex login`, which Aria
//! never runs.
//!
//! Aria sends only fixed requests and answers none: a request from the
//! server during a login is unexpected, so it ends the attempt.

use std::ffi::OsStr;
use std::process::Command;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{SignInError, SignInMethod, SignInProgress, link, sign_in_directory};
use crate::chat::cli_child::{Capture, CliChild, Input, Next};

const INITIALIZE: i64 = 0;
const LOGIN_START: i64 = 1;
const LOGIN_CANCEL: i64 = 2;

const LOGIN_COMPLETED: &str = "account/login/completed";

/// How long a cancelled or timed-out attempt waits for Codex to drop its
/// login before the app-server is stopped anyway.
const CANCEL_EXCHANGE: Duration = Duration::from_secs(1);

/// JSON-RPC errors for a request the server can't take as sent: an
/// app-server too old for it, or a config that rules the login out.
const UNSUPPORTED_CODES: &[i64] = &[-32600, -32601, -32602];

/// Runs `command`, Codex with its environment, as `codex app-server` and
/// signs in through it. `progress` gets the validated link or code once.
pub(in crate::chat) fn sign_in(
    mut command: Command,
    method: SignInMethod,
    timeout: Duration,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(SignInProgress),
) -> Result<(), SignInError> {
    if cancel.is_cancelled() {
        return Err(SignInError::Cancelled);
    }
    let deadline = Instant::now() + timeout;
    let directory = sign_in_directory()?;
    command.arg("app-server").current_dir(directory.path());
    let binary = command.get_program().to_owned();
    let child = CliChild::spawn(&mut command, Input::Pipe, Capture::Keep, Capture::Discard)
        .map_err(|error| SignInError::cli_error(error, &binary, timeout))?;
    let mut server = AppServer {
        child,
        deadline,
        binary: &binary,
        timeout,
    };

    let mut login_id = None;
    let outcome = log_in(&mut server, method, &mut login_id, cancel, progress);
    if let (Err(SignInError::Cancelled | SignInError::Timeout(_)), Some(login_id)) =
        (&outcome, &login_id)
    {
        server.cancel_login(login_id);
    }
    match server.child.finish() {
        Ok(_) => outcome,
        Err(error) => Err(SignInError::cli_error(error, &binary, timeout)),
    }
}

/// `login_id` holds the started login once its offer passes the checks, so a
/// cancel or timeout can drop it.
fn log_in(
    server: &mut AppServer<'_>,
    method: SignInMethod,
    login_id: &mut Option<String>,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(SignInProgress),
) -> Result<(), SignInError> {
    let client = json!({
        "clientInfo": {
            "name": "aria",
            "title": "Aria",
            "version": env!("CARGO_PKG_VERSION"),
        }
    });
    server.request(INITIALIZE, "initialize", client)?;
    // A Codex without `app-server` takes the word for something else, such
    // as a prompt. Whatever it does instead of answering, it can't sign in
    // this way, however often it is asked.
    let initialized = server
        .response(INITIALIZE, cancel)
        .map_err(|error| match error {
            SignInError::Failed => SignInError::Unsupported,
            error => error,
        })?;
    if rpc_result(initialized)?
        .get("userAgent")
        .and_then(Value::as_str)
        .is_none_or(|agent| agent.trim().is_empty())
    {
        return Err(SignInError::Unsupported);
    }
    server.send(&json!({ "method": "initialized" }))?;
    let login = match method {
        SignInMethod::Browser => "chatgpt",
        SignInMethod::DeviceCode => "chatgptDeviceCode",
    };
    server.request(LOGIN_START, "account/login/start", json!({ "type": login }))?;
    let started = rpc_result(server.response(LOGIN_START, cancel)?)?;
    let (started, offered) = offer(method, started)?;
    let login_id = login_id.insert(started);
    if cancel.is_cancelled() {
        return Err(SignInError::Cancelled);
    }
    progress(offered);

    loop {
        match server.next(cancel)? {
            Message::Notification { method, params } if method == LOGIN_COMPLETED => {
                let completed: LoginCompleted =
                    serde_json::from_value(params).map_err(|_| SignInError::Failed)?;
                if completed.login_id.as_ref() == Some(login_id) {
                    return if completed.success {
                        Ok(())
                    } else {
                        Err(SignInError::Failed)
                    };
                }
            }
            Message::Notification { .. } => {}
            Message::Response { .. } => return Err(SignInError::Failed),
        }
    }
}

fn rpc_result(outcome: Result<Value, i64>) -> Result<Value, SignInError> {
    outcome.map_err(|code| {
        if UNSUPPORTED_CODES.contains(&code) {
            SignInError::Unsupported
        } else {
            SignInError::Failed
        }
    })
}

/// The login Codex started, and what the user needs to finish it, if it is
/// the kind asked for and passes every check.
fn offer(method: SignInMethod, result: Value) -> Result<(String, SignInProgress), SignInError> {
    let started: LoginStarted = serde_json::from_value(result).map_err(|_| SignInError::Failed)?;
    let (login_id, offered) = match (method, started) {
        (SignInMethod::Browser, LoginStarted::Browser { login_id, auth_url }) => {
            (login_id, SignInProgress::Link(auth_url))
        }
        (
            SignInMethod::DeviceCode,
            LoginStarted::DeviceCode {
                login_id,
                verification_url,
                user_code,
            },
        ) => (
            login_id,
            SignInProgress::DeviceCode {
                verification_url,
                user_code,
            },
        ),
        _ => return Err(SignInError::Failed),
    };
    if login_id.is_empty() || !validate_offer(&offered) {
        return Err(SignInError::Failed);
    }
    Ok((login_id, offered))
}

pub(super) fn validate_offer(offered: &SignInProgress) -> bool {
    match offered {
        SignInProgress::Link(url) => link::validate_codex_auth_url(url),
        SignInProgress::DeviceCode {
            verification_url,
            user_code,
        } => {
            link::validate_codex_device_page(verification_url)
                && link::validate_user_code(user_code)
        }
    }
}

struct AppServer<'a> {
    child: CliChild,
    deadline: Instant,
    binary: &'a OsStr,
    timeout: Duration,
}

impl AppServer<'_> {
    fn request(&mut self, id: i64, method: &str, params: Value) -> Result<(), SignInError> {
        self.send(&json!({ "id": id, "method": method, "params": params }))
    }

    fn send(&mut self, message: &Value) -> Result<(), SignInError> {
        let line = serde_json::to_vec(message).map_err(|_| SignInError::Failed)?;
        self.child
            .send(&line)
            .map_err(|error| SignInError::cli_error(error, self.binary, self.timeout))
    }

    /// The answer to request `id`: its result, or its error's code.
    /// Notifications before it are skipped. Any other response, or the
    /// server's exit, fails.
    fn response(
        &mut self,
        id: i64,
        cancel: &CancelToken,
    ) -> Result<Result<Value, i64>, SignInError> {
        loop {
            match self.next(cancel)? {
                Message::Notification { .. } => {}
                Message::Response {
                    id: answered,
                    outcome,
                } if answered == id => return Ok(outcome),
                Message::Response { .. } => return Err(SignInError::Failed),
            }
        }
    }

    /// The server's exit fails the attempt: it never ends one that worked.
    fn next(&mut self, cancel: &CancelToken) -> Result<Message, SignInError> {
        match self.child.next(self.deadline, cancel) {
            Ok(Next::Line(line)) => parse(&line),
            Ok(Next::End) => Err(SignInError::Failed),
            Err(error) => Err(SignInError::cli_error(error, self.binary, self.timeout)),
        }
    }

    /// Asks Codex to drop `login_id`, so its callback stops listening, and
    /// waits briefly for the answer. The attempt has already ended, so
    /// nothing here changes how.
    fn cancel_login(&mut self, login_id: &str) {
        let deadline = Instant::now() + CANCEL_EXCHANGE;
        let never = CancelToken::never();
        if self
            .request(
                LOGIN_CANCEL,
                "account/login/cancel",
                json!({ "loginId": login_id }),
            )
            .is_err()
        {
            return;
        }
        while let Ok(Next::Line(line)) = self.child.next(deadline, &never) {
            if matches!(parse(&line), Ok(Message::Response { id, .. }) if id == LOGIN_CANCEL) {
                return;
            }
        }
    }
}

enum Message {
    Response {
        id: Value,
        outcome: Result<Value, i64>,
    },
    Notification {
        method: String,
        params: Value,
    },
}

#[derive(Deserialize)]
struct Record {
    id: Option<Value>,
    method: Option<String>,
    params: Option<Value>,
    result: Option<Value>,
    error: Option<RpcError>,
}

#[derive(Deserialize)]
struct RpcError {
    code: i64,
}

/// A line that is not a message, or is a request, fails the attempt.
fn parse(line: &[u8]) -> Result<Message, SignInError> {
    let record: Record = serde_json::from_slice(line).map_err(|_| SignInError::Failed)?;
    match record {
        Record {
            id: None,
            method: Some(method),
            params,
            result: None,
            error: None,
        } => Ok(Message::Notification {
            method,
            params: params.unwrap_or(Value::Null),
        }),
        Record {
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        } => Ok(Message::Response {
            id,
            outcome: Ok(result),
        }),
        Record {
            id: Some(id),
            method: None,
            params: None,
            result: None,
            error: Some(error),
        } => Ok(Message::Response {
            id,
            outcome: Err(error.code),
        }),
        _ => Err(SignInError::Failed),
    }
}

/// `account/login/start`'s result for the two logins Aria asks for.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum LoginStarted {
    #[serde(rename = "chatgpt", rename_all = "camelCase")]
    Browser { login_id: String, auth_url: String },
    #[serde(rename = "chatgptDeviceCode", rename_all = "camelCase")]
    DeviceCode {
        login_id: String,
        verification_url: String,
        user_code: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginCompleted {
    login_id: Option<String>,
    success: bool,
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::chat::cli_child::testing::{
        PATIENCE, detach_a_pipe_holder, fake_executable, stop_the_pipe_holder,
    };

    const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=s1";
    const DEVICE_PAGE: &str = "https://auth.openai.com/codex/device";

    const INITIALIZED: &str = r#"{"id":0,"result":{"userAgent":"fake"}}"#;
    const COMPLETED: &str = r#"{"method":"account/login/completed","params":{"loginId":"L1","success":true,"error":null}}"#;
    const CANCELLED: &str = r#"{"id":2,"result":{"status":"canceled"}}"#;

    fn browser_started(auth_url: &str) -> String {
        format!(r#"{{"id":1,"result":{{"type":"chatgpt","loginId":"L1","authUrl":"{auth_url}"}}}}"#)
    }

    fn device_started(page: &str, code: &str) -> String {
        format!(
            r#"{{"id":1,"result":{{"type":"chatgptDeviceCode","loginId":"L1","verificationUrl":"{page}","userCode":"{code}"}}}}"#
        )
    }

    /// A `case` arm that answers each line sending `method` with `replies`,
    /// or runs `then` (such as `exit 3`).
    fn on(method: &str, replies: &[&str], then: &str) -> String {
        let says: String = replies
            .iter()
            .map(|reply| format!("say '{reply}'; "))
            .collect();
        format!("    *'\"method\":\"{method}\"'*) {says}{then} ;;\n")
    }

    /// A stand-in `codex app-server` that logs each line it reads to
    /// `stdin.log` and answers as `arms` say.
    struct Fake {
        directory: tempfile::TempDir,
        binary: std::path::PathBuf,
    }

    impl Fake {
        fn new(arms: &[String]) -> Self {
            Self::with_prelude("", arms)
        }

        fn with_prelude(prelude: &str, arms: &[String]) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let log = directory.path().join("stdin.log");
            let body = format!(
                r#"[ "$*" = app-server ] || exit 9
say() {{ printf '%s\n' "$1"; }}
{prelude}
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{log}'
  case "$line" in
{arms}
  esac
done"#,
                log = log.display(),
                arms = arms.concat(),
            );
            let binary = fake_executable(directory.path(), "codex", &body);
            Self { directory, binary }
        }

        fn sign_in(
            &self,
            method: SignInMethod,
            timeout: Duration,
            cancel: &CancelToken,
        ) -> (Result<(), SignInError>, Vec<SignInProgress>) {
            let mut offered = Vec::new();
            let outcome = sign_in(
                Command::new(&self.binary),
                method,
                timeout,
                cancel,
                &mut |progress| offered.push(progress),
            );
            (outcome, offered)
        }

        fn browser(&self) -> (Result<(), SignInError>, Vec<SignInProgress>) {
            self.sign_in(SignInMethod::Browser, PATIENCE, &CancelToken::never())
        }

        fn sent(&self) -> Vec<Value> {
            std::fs::read_to_string(self.directory.path().join("stdin.log"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).expect("Aria sends JSON lines"))
                .collect()
        }
    }

    fn methods(sent: &[Value]) -> Vec<&str> {
        sent.iter()
            .map(|message| message["method"].as_str().unwrap_or("?"))
            .collect()
    }

    #[test]
    fn a_browser_sign_in_offers_the_link_and_ends_with_its_completion() {
        let fake = Fake::new(&[
            on("initialize", &[INITIALIZED], ""),
            on(
                "account/login/start",
                &[
                    &browser_started(AUTH_URL),
                    r#"{"method":"account/updated","params":{"authMode":"chatgpt"}}"#,
                    COMPLETED,
                ],
                "",
            ),
        ]);

        let (outcome, offered) = fake.browser();

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(offered, [SignInProgress::Link(AUTH_URL.to_owned())]);
        let sent = fake.sent();
        assert_eq!(
            methods(&sent),
            ["initialize", "initialized", "account/login/start"]
        );
        assert_eq!(sent[0]["id"], 0);
        assert_eq!(sent[0]["params"]["clientInfo"]["name"], "aria");
        assert_eq!(
            sent[0]["params"]["clientInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(sent[1].get("id").is_none());
        assert_eq!(sent[2]["id"], 1);
        assert_eq!(sent[2]["params"], json!({ "type": "chatgpt" }));
    }

    #[test]
    fn a_device_sign_in_offers_the_page_and_code_together() {
        let fake = Fake::new(&[
            on("initialize", &[INITIALIZED], ""),
            on(
                "account/login/start",
                &[&device_started(DEVICE_PAGE, "ABCD-1234"), COMPLETED],
                "",
            ),
        ]);

        let (outcome, offered) =
            fake.sign_in(SignInMethod::DeviceCode, PATIENCE, &CancelToken::never());

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            offered,
            [SignInProgress::DeviceCode {
                verification_url: DEVICE_PAGE.to_owned(),
                user_code: "ABCD-1234".to_owned(),
            }]
        );
        assert_eq!(
            fake.sent()[2]["params"],
            json!({ "type": "chatgptDeviceCode" })
        );
    }

    #[test]
    fn an_unexpected_answer_fails_without_an_offer() {
        let started = browser_started(AUTH_URL);
        let cases = [
            // A reply to a request Aria never sent.
            vec![
                on("initialize", &[INITIALIZED], ""),
                on("account/login/start", &[r#"{"id":7,"result":{}}"#], ""),
            ],
            // A device login for a browser sign-in.
            vec![
                on("initialize", &[INITIALIZED], ""),
                on(
                    "account/login/start",
                    &[&device_started(DEVICE_PAGE, "ABCD")],
                    "",
                ),
            ],
            vec![
                on("initialize", &[INITIALIZED], ""),
                on(
                    "account/login/start",
                    &[r#"{"id":1,"result":{"type":"apiKey"}}"#],
                    "",
                ),
            ],
            vec![
                on("initialize", &[INITIALIZED], ""),
                on("account/login/start", &[&started.replace("L1", "")], ""),
            ],
            vec![
                on("initialize", &[INITIALIZED], ""),
                on("account/login/start", &["not json"], ""),
            ],
            // A request from the server.
            vec![
                on("initialize", &[INITIALIZED], ""),
                on(
                    "account/login/start",
                    &[r#"{"id":5,"method":"item/tool/call","params":{}}"#],
                    "",
                ),
            ],
            vec![on(
                "initialize",
                &[r#"{"id":0,"error":{"code":-32603,"message":"secret"}}"#],
                "",
            )],
        ];
        for arms in cases {
            let fake = Fake::new(&arms);

            let (outcome, offered) = fake.browser();

            assert!(
                matches!(outcome, Err(SignInError::Failed)),
                "{arms:?}: {outcome:?}"
            );
            assert!(offered.is_empty(), "{arms:?}");
        }
    }

    #[test]
    fn a_codex_that_does_not_answer_initialize_cannot_sign_in_this_way() {
        let cases = [
            vec![on("initialize", &[r#"{"id":5,"result":{}}"#], "")],
            vec![on("initialize", &[r#"{"id":"0","result":{}}"#], "")],
            vec![on("initialize", &["not json"], "")],
            vec![on("initialize", &[r#"{"id":0}"#], "")],
            vec![on(
                "initialize",
                &[r#"{"id":0,"method":"item/tool/call","params":{}}"#],
                "",
            )],
            vec![on("initialize", &[], "exit 0")],
        ];
        for arms in cases {
            let fake = Fake::new(&arms);

            let (outcome, offered) = fake.browser();

            assert!(
                matches!(outcome, Err(SignInError::Unsupported)),
                "{arms:?}: {outcome:?}"
            );
            assert!(offered.is_empty(), "{arms:?}");
        }

        // An old Codex reads `app-server` as a prompt: it exits, or opens an
        // interactive session that never speaks JSON-RPC.
        let directory = tempfile::tempdir().unwrap();
        for (name, body) in [
            ("exits", "exit 2"),
            ("interactive", "echo 'Welcome to Codex'; exec sleep 30"),
        ] {
            let codex = fake_executable(directory.path(), name, body);
            let started = Instant::now();

            let outcome = sign_in(
                Command::new(codex),
                SignInMethod::Browser,
                PATIENCE,
                &CancelToken::never(),
                &mut |_| panic!("nothing should be offered"),
            );

            assert!(
                matches!(outcome, Err(SignInError::Unsupported)),
                "{name}: {outcome:?}"
            );
            assert!(started.elapsed() < Duration::from_secs(2), "{name}");
        }
    }

    #[test]
    fn an_invalid_initialize_result_never_starts_a_login() {
        for result in [
            "false",
            "{}",
            r#"{"userAgent":42}"#,
            r#"{"userAgent":" \t "}"#,
        ] {
            let reply = format!(r#"{{"id":0,"result":{result}}}"#);
            let fake = Fake::new(&[
                on("initialize", &[&reply], ""),
                on("account/login/start", &[], "exit 1"),
            ]);

            let (outcome, offered) = fake.browser();

            assert!(matches!(outcome, Err(SignInError::Unsupported)), "{result}");
            assert!(offered.is_empty());
            assert_eq!(methods(&fake.sent()), ["initialize"]);
        }
    }

    #[test]
    fn an_app_server_that_cannot_take_the_login_makes_it_unsupported() {
        for code in [-32600, -32601, -32602] {
            let error = format!(r#"{{"id":1,"error":{{"code":{code},"message":"secret"}}}}"#);
            let fake = Fake::new(&[
                on("initialize", &[INITIALIZED], ""),
                on("account/login/start", &[&error], ""),
            ]);

            let (outcome, offered) = fake.browser();

            assert!(
                matches!(outcome, Err(SignInError::Unsupported)),
                "{code}: {outcome:?}"
            );
            assert!(offered.is_empty());
        }
    }

    #[test]
    fn an_unsafe_offer_is_never_made() {
        let offers = [
            browser_started(&AUTH_URL.replace("auth.openai.com", "evil.example")),
            browser_started(&AUTH_URL.replace("%3A1455", "%3A9999")),
            browser_started(&AUTH_URL.replace("127.0.0.1", "evil.example")),
            browser_started(&format!("{AUTH_URL}&state=s2")),
        ];
        for offer in &offers {
            let fake = Fake::new(&[
                on("initialize", &[INITIALIZED], ""),
                on("account/login/start", &[offer, COMPLETED], ""),
            ]);

            let (outcome, offered) = fake.browser();

            assert!(
                matches!(outcome, Err(SignInError::Failed)),
                "{offer}: {outcome:?}"
            );
            assert!(offered.is_empty(), "{offer}");
        }

        for offer in [
            device_started("https://evil.example/codex/device", "ABCD-1234"),
            device_started(DEVICE_PAGE, "abcd-1234"),
            device_started(DEVICE_PAGE, "ABCD--1234"),
        ] {
            let fake = Fake::new(&[
                on("initialize", &[INITIALIZED], ""),
                on("account/login/start", &[&offer, COMPLETED], ""),
            ]);

            let (outcome, offered) =
                fake.sign_in(SignInMethod::DeviceCode, PATIENCE, &CancelToken::never());

            assert!(
                matches!(outcome, Err(SignInError::Failed)),
                "{offer}: {outcome:?}"
            );
            assert!(offered.is_empty(), "{offer}");
        }
    }

    #[test]
    fn only_a_successful_completion_of_this_login_ends_it() {
        let failed = Fake::new(&[
            on("initialize", &[INITIALIZED], ""),
            on(
                "account/login/start",
                &[
                    &browser_started(AUTH_URL),
                    &COMPLETED.replace("true", "false"),
                ],
                "",
            ),
        ]);
        let (outcome, _) = failed.browser();
        assert!(matches!(outcome, Err(SignInError::Failed)), "{outcome:?}");

        let exited = Fake::new(&[
            on("initialize", &[INITIALIZED], ""),
            on(
                "account/login/start",
                &[&browser_started(AUTH_URL)],
                "exit 0",
            ),
        ]);
        let (outcome, offered) = exited.browser();
        assert!(matches!(outcome, Err(SignInError::Failed)), "{outcome:?}");
        assert_eq!(offered.len(), 1);

        // Another login's completion leaves this one waiting, until the
        // deadline cancels it.
        let other = Fake::new(&[
            on("initialize", &[INITIALIZED], ""),
            on(
                "account/login/start",
                &[&browser_started(AUTH_URL), &COMPLETED.replace("L1", "L2")],
                "",
            ),
            on("account/login/cancel", &[CANCELLED], ""),
        ]);
        let (outcome, _) = other.sign_in(
            SignInMethod::Browser,
            Duration::from_millis(500),
            &CancelToken::never(),
        );
        assert!(
            matches!(outcome, Err(SignInError::Timeout(_))),
            "{outcome:?}"
        );
        let sent = other.sent();
        assert_eq!(
            sent.last()
                .map(|cancel| (&cancel["method"], &cancel["params"])),
            Some((&json!("account/login/cancel"), &json!({ "loginId": "L1" })))
        );
    }

    #[test]
    fn closing_stdout_ends_the_exchange_after_the_last_complete_line() {
        use rustix::process::{Pid, test_kill_process};

        let fake = Fake::new(&[
            on("initialize", &[INITIALIZED], ""),
            on(
                "account/login/start",
                &[&browser_started(AUTH_URL)],
                r#"echo $$ > "$0.pid"; printf incomplete; exec 1>&-; exec sleep 30"#,
            ),
        ]);
        let started = Instant::now();

        let (outcome, offered) = fake.browser();

        assert!(matches!(outcome, Err(SignInError::Failed)), "{outcome:?}");
        assert_eq!(offered, [SignInProgress::Link(AUTH_URL.to_owned())]);
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid = std::fs::read_to_string(fake.binary.with_extension("pid")).unwrap();
        let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        assert!(test_kill_process(pid).is_err(), "the server was not reaped");
    }

    #[test]
    fn a_cancelled_sign_in_cancels_its_login() {
        let fake = Fake::new(&[
            on("initialize", &[INITIALIZED], ""),
            on("account/login/start", &[&browser_started(AUTH_URL)], ""),
            on("account/login/cancel", &[CANCELLED], ""),
        ]);
        let cancel = CancelToken::new();
        let started = Instant::now();

        let outcome = sign_in(
            Command::new(&fake.binary),
            SignInMethod::Browser,
            PATIENCE,
            &cancel,
            &mut |_| cancel.cancel(),
        );

        assert!(
            matches!(outcome, Err(SignInError::Cancelled)),
            "{outcome:?}"
        );
        assert!(started.elapsed() < CANCEL_EXCHANGE);
        let sent = fake.sent();
        assert_eq!(sent.last().map(|cancel| &cancel["id"]), Some(&json!(2)));
        assert_eq!(
            sent.last()
                .map(|cancel| (&cancel["method"], &cancel["params"])),
            Some((&json!("account/login/cancel"), &json!({ "loginId": "L1" })))
        );
    }

    #[test]
    fn a_cancel_before_codex_names_its_login_sends_nothing_more() {
        let fake = Fake::new(&[on("initialize", &[], "")]);
        let cancel = CancelToken::new();
        let log = fake.directory.path().join("stdin.log");
        // Cancels once the fake has read `initialize`, so a slow start under
        // load can't hide what Aria sent.
        let canceller = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                while std::fs::metadata(&log).map_or(true, |log| log.len() == 0)
                    && started.elapsed() < PATIENCE
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                cancel.cancel();
            })
        };

        let (outcome, offered) = fake.sign_in(SignInMethod::Browser, PATIENCE, &cancel);

        canceller.join().unwrap();
        assert!(
            matches!(outcome, Err(SignInError::Cancelled)),
            "{outcome:?}"
        );
        assert!(offered.is_empty());
        assert_eq!(methods(&fake.sent()), ["initialize"]);
    }

    #[test]
    fn a_missing_cli_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("codex");

        let outcome = sign_in(
            Command::new(&binary),
            SignInMethod::Browser,
            PATIENCE,
            &CancelToken::never(),
            &mut |_| {},
        );

        assert!(
            matches!(&outcome, Err(SignInError::Missing { binary: path }) if *path == binary),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_detached_descendant_holding_the_pipes_does_not_hold_the_sign_in() {
        let directory = tempfile::tempdir().unwrap();
        let fake = Fake::with_prelude(
            &detach_a_pipe_holder(directory.path()),
            &[
                on("initialize", &[INITIALIZED], ""),
                on(
                    "account/login/start",
                    &[&browser_started(AUTH_URL), COMPLETED],
                    "",
                ),
            ],
        );
        let started = Instant::now();

        let (outcome, _) = fake.browser();

        stop_the_pipe_holder(directory.path());
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
