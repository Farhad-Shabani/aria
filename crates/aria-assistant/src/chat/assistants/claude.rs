pub(super) mod skills;

use std::borrow::Cow;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use serde::Deserialize;

use super::{Login, Program, Reply, Run, Tools, browser_app, progress, provider_failure};
use crate::chat::{
    AssistantError, AssistantModel, SessionSpec, Step, StepSink, models,
    prompt_run::{AnswerShape, PromptAnswer},
};

pub(in crate::chat) static PROGRAM: Program = Program {
    kind: browser_app(
        "https://code.claude.com/docs/en/setup",
        "claude auth login",
        "claude auth status",
    ),
    binary: "claude",
    login: Login::Browser(&["auth", "login"]),
    status_args: &["auth", "status"],
    sign_in_fix: "run `claude` in Terminal, then type `/login`",
    signed_out,
    extra_variable,
};

fn signed_out(stdout: &[u8], stderr: &[u8]) -> bool {
    /// Struct (not Value) so duplicate `loggedIn` or `authMethod` keys fail deserialization.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct AuthStatus {
        logged_in: bool,
        auth_method: String,
    }

    let Ok(stdout) = str::from_utf8(stdout) else {
        return false;
    };
    stderr.trim_ascii().is_empty()
        && stdout.trim_ascii_start().starts_with('{')
        && serde_json::from_str::<AuthStatus>(stdout)
            .is_ok_and(|status| !status.logged_in && status.auth_method == "none")
}

fn extra_variable(name: &str) -> bool {
    // Inherited from a Claude Code session, these make the CLI refuse to nest.
    !matches!(name, "CLAUDECODE" | "CLAUDE_CODE")
        && ["ANTHROPIC_", "CLAUDE_", "CLOUD_ML_", "AWS_", "GOOGLE_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

const REQUEST_ID: &str = "aria-model-list";

pub(crate) fn extract_with_claude(
    workdir: &Path,
    model: &str,
    system_prompt: &str,
    message: &str,
    cancel: &CancelToken,
    timeout: Duration,
) -> Result<String, AssistantError> {
    Run::new(message, cancel, timeout).execute(
        extraction_command(workdir, model, system_prompt),
        None,
        |output| parse_claude(&output.stdout).map(|reply| reply.text),
    )
}

fn extraction_command(workdir: &Path, model: &str, system_prompt: &str) -> Command {
    let mut command = PROGRAM.command(Path::new(PROGRAM.binary));
    confine(&mut command, Tools::Off);
    stream(&mut command);
    command
        .arg("--no-session-persistence")
        .args(["--system-prompt", system_prompt, "--model", model])
        .current_dir(workdir);
    command
}

fn stream(command: &mut Command) {
    command.args(["-p", "--output-format", "stream-json", "--verbose"]);
}

/// `--restricted` ignores user, project and local settings, and
/// `--strict-mcp-config` every MCP server.
fn confine(command: &mut Command, tools: Tools) {
    let allowed = match tools {
        Tools::Off => "",
        Tools::Reading => "Read,Glob,Grep,Skill",
    };
    command.args(["--restricted", "--strict-mcp-config", "--tools", allowed]);
}

pub(super) fn run_chat(
    mut run: Run<'_>,
    binary: &Path,
    home: &Path,
    config: Option<&Path>,
    spec: SessionSpec<'_>,
    steps: &mut dyn StepSink,
) -> Result<Reply, AssistantError> {
    let mut command = chat_command(binary, &spec);
    command.env("HOME", home);
    match config {
        Some(path) => command.env("CLAUDE_CONFIG_DIR", path),
        None => command.env_remove("CLAUDE_CONFIG_DIR"),
    };
    let _skills = run.prepare(|timeout, cancel| {
        skills::attach(&mut command, spec.skill.as_ref(), timeout, cancel)
    })?;
    run.execute(
        command,
        Some(&mut progress(&PROGRAM, steps, step)),
        |output| parse_claude(&output.stdout),
    )
}

fn chat_command(binary: &Path, spec: &SessionSpec<'_>) -> Command {
    let mut command = PROGRAM.command(binary);
    stream(&mut command);
    confine(&mut command, Tools::Reading);
    if let Some(model_id) = spec.model_id {
        command.args(["--model", model_id]);
    }
    if let Some(resume) = spec.resume {
        command.args(["--resume", resume]);
    }
    command.current_dir(spec.workdir);
    command
}

/// `structured_output` carries the answer.
pub(super) fn prompt_command(
    binary: &Path,
    workdir: &Path,
    model_id: Option<&str>,
    shape: AnswerShape,
) -> Command {
    let mut command = PROGRAM.command(binary);
    command
        .args(["-p", "--output-format", "json"])
        .args(["--json-schema", shape.schema()])
        .arg("--no-session-persistence");
    confine(&mut command, Tools::Off);
    command.current_dir(workdir);
    if let Some(model_id) = model_id {
        command.args(["--model", model_id]);
    }
    command
}

pub(super) fn models(
    mut command: Command,
    cancel: &CancelToken,
) -> Result<Vec<AssistantModel>, AssistantError> {
    command.arg("-p");
    confine(&mut command, Tools::Off);
    command
        .args(["--no-session-persistence", "--input-format", "stream-json"])
        .args(["--output-format", "stream-json", "--verbose"])
        .env_remove("CLAUDE_CODE_ENTRYPOINT");
    models::discover(
        command,
        "{\"type\":\"control_request\",\"request_id\":\"aria-model-list\",\"request\":{\"subtype\":\"initialize\",\"hooks\":{}}}\n",
        parse_models,
        cancel,
    )
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    value: String,
    #[serde(rename = "displayName")]
    display_name: String,
}

fn parse_models(stdout: &str) -> Result<Vec<AssistantModel>, AssistantError> {
    for (index, line) in stdout.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let event: serde_json::Value = serde_json::from_str(line).map_err(|_| {
            AssistantError::Malformed(format!(
                "model discovery line {} is not valid JSON",
                index + 1
            ))
        })?;
        if event["type"] != "control_response" || event["response"]["request_id"] != REQUEST_ID {
            continue;
        }
        if event["response"]["subtype"] != "success" {
            return Err(AssistantError::Failed(
                "model discovery was refused".to_owned(),
            ));
        }
        let catalog: Catalog = serde_json::from_value(event["response"]["response"].clone())
            .map_err(|_| {
                AssistantError::Malformed("the model list could not be read".to_owned())
            })?;
        return Ok(catalog
            .models
            .into_iter()
            .filter(|model| model.value != "default")
            .map(|model| AssistantModel {
                id: model.value,
                name: model.display_name,
            })
            .collect());
    }
    Err(AssistantError::Malformed(
        "model discovery returned no initialization response".to_owned(),
    ))
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Envelope<'a> {
    #[serde(rename = "result")]
    Result {
        #[serde(default)]
        is_error: bool,
        #[serde(borrow, default)]
        result: Cow<'a, str>,
        #[serde(borrow)]
        session_id: Cow<'a, str>,
    },
    #[serde(other)]
    Other,
}

/// The stream ends with the envelope; everything before it was a step. A
/// stream with no envelope died early, whatever its last line says.
pub(super) fn parse_claude(stdout: &str) -> Result<Reply, AssistantError> {
    let last = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let envelope: Envelope<'_> = serde_json::from_str(last)
        .map_err(|_| AssistantError::Malformed("the result is not an envelope".to_owned()))?;
    let Envelope::Result {
        is_error,
        result,
        session_id,
    } = envelope
    else {
        return Err(AssistantError::Malformed(
            "the stream has no result".to_owned(),
        ));
    };
    if is_error {
        return Err(provider_failure());
    }
    Ok(Reply {
        text: result.into_owned(),
        session_id: session_id.into_owned(),
    })
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum PromptEnvelope {
    #[serde(rename = "result")]
    Result {
        #[serde(default)]
        is_error: bool,
        structured_output: Option<serde_json::Value>,
    },
    #[serde(other)]
    Other,
}

/// `--output-format json` writes one envelope. The answer is its
/// `structured_output`; `result` holds the same object as a string.
pub(super) fn parse_prompt(
    stdout: &str,
    shape: AnswerShape,
) -> Result<PromptAnswer, AssistantError> {
    let envelope: PromptEnvelope = serde_json::from_str(stdout.trim())
        .map_err(|_| AssistantError::Malformed("the output is not an envelope".to_owned()))?;
    let PromptEnvelope::Result {
        is_error,
        structured_output,
    } = envelope
    else {
        return Err(AssistantError::Malformed(
            "the output has no result".to_owned(),
        ));
    };
    if is_error {
        return Err(provider_failure());
    }
    let answer = structured_output.ok_or_else(|| {
        AssistantError::Malformed("the result has no structured output".to_owned())
    })?;
    shape.read(answer)
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Line {
    #[serde(rename = "assistant")]
    Assistant { message: Message },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Vec<Block>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Block {
    #[serde(rename = "thinking")]
    Thinking,
    #[serde(rename = "tool_use")]
    ToolUse {
        name: String,
        #[serde(default)]
        input: ToolInput,
    },
    #[serde(other)]
    Other,
}

#[derive(Default, Deserialize)]
struct ToolInput {
    #[serde(default)]
    skill: String,
}

pub(super) fn step(line: &str) -> Result<Option<Step>, serde_json::Error> {
    let Line::Assistant { message } = serde_json::from_str(line)? else {
        return Ok(None);
    };
    Ok(message.content.into_iter().find_map(|block| match block {
        Block::Thinking => Some(Step::Thinking),
        Block::ToolUse { name, input } => match name.as_str() {
            "Read" | "Glob" => Some(Step::Reading),
            "Grep" => Some(Step::Searching),
            "Skill" => Some(Step::skill(skills::skill_name(&input.skill))),
            // `--tools` bounds what can appear; a new name is not news.
            _ => None,
        },
        Block::Other => None,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::tests::argv;
    use super::*;

    #[test]
    fn the_claude_command_runs_without_tools() {
        let command = extraction_command(Path::new("/tmp"), "sonnet", "rules");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2).any(|pair| pair == ["--tools", ""]),
            "{args:?}"
        );
        assert!(args.contains(&"--restricted".to_owned()), "{args:?}");
        assert!(args.contains(&"--strict-mcp-config".to_owned()), "{args:?}");
        assert!(
            args.contains(&"--no-session-persistence".to_owned()),
            "{args:?}"
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/tmp")));
    }

    #[test]
    fn the_claude_command_passes_its_prompt_and_model() {
        let args: Vec<String> = extraction_command(Path::new("/tmp"), "sonnet", "rules")
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--system-prompt", "rules"]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|pair| pair == ["--model", "sonnet"]),
            "{args:?}"
        );
    }

    #[test]
    fn claude_gets_a_model_and_a_resume_only_when_asked() {
        let args = |resume, model_id| {
            argv(&chat_command(
                Path::new(PROGRAM.binary),
                &SessionSpec {
                    workdir: Path::new("/work"),
                    model_id,
                    resume,
                    skill: None,
                },
            ))
        };
        let fresh = args(None, None);
        assert!(!fresh.contains(&"--model".to_owned()), "{fresh:?}");
        assert!(!fresh.contains(&"--resume".to_owned()), "{fresh:?}");
        assert!(fresh.contains(&"--restricted".to_owned()), "{fresh:?}");

        let resumed = args(Some("s-1"), Some("opus"));
        assert!(resumed.ends_with(&[
            "--model".into(),
            "opus".into(),
            "--resume".into(),
            "s-1".into()
        ]));
    }

    #[test]
    fn a_claude_stream_that_ends_before_its_envelope_is_malformed() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init","session_id":"abc-123"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[]},"session_id":"abc-123"}"#,
            "\n",
        );

        assert!(matches!(
            parse_claude(stdout),
            Err(AssistantError::Malformed(reason)) if reason.contains("no result")
        ));
    }

    #[test]
    fn claude_output_that_is_not_an_envelope_is_malformed() {
        assert!(matches!(
            parse_claude("Welcome to Claude"),
            Err(AssistantError::Malformed(_))
        ));
    }

    #[test]
    fn a_claude_stream_ends_with_its_envelope() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init","session_id":"abc-123"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"hi","session_id":"abc-123"}"#,
            "\n",
        );

        let reply = parse_claude(stdout).expect("the stream should parse");

        assert_eq!(reply.text, "hi");
        assert_eq!(reply.session_id, "abc-123");
    }

    #[test]
    fn claude_lines_map_to_steps_by_tool() {
        let assistant =
            |block: &str| format!(r#"{{"type":"assistant","message":{{"content":[{block}]}}}}"#);
        let cases = [
            (
                assistant(r#"{"type":"thinking","thinking":"hm"}"#),
                Some(Step::Thinking),
            ),
            (
                assistant(
                    r#"{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}"#,
                ),
                Some(Step::Reading),
            ),
            (
                assistant(r#"{"type":"tool_use","id":"t2","name":"Glob","input":{}}"#),
                Some(Step::Reading),
            ),
            (
                assistant(r#"{"type":"tool_use","id":"t3","name":"Grep","input":{}}"#),
                Some(Step::Searching),
            ),
            (
                assistant(
                    r#"{"type":"tool_use","id":"t4","name":"Skill","input":{"skill":"pair"}}"#,
                ),
                Some(Step::Skill("pair".to_owned())),
            ),
            (
                assistant(r#"{"type":"tool_use","name":"Skill","input":{"skill":"aria:draft"}}"#),
                Some(Step::skill("draft")),
            ),
            (
                assistant(r#"{"type":"tool_use","name":"Skill","input":{"skill":"team:draft"}}"#),
                Some(Step::skill("team:draft")),
            ),
            (
                assistant(r#"{"type":"tool_use","id":"t5","name":"WebFetch","input":{}}"#),
                None,
            ),
            (assistant(r#"{"type":"text","text":"the reply"}"#), None),
            (r#"{"type":"system","subtype":"init"}"#.to_owned(), None),
            (String::new(), None),
        ];
        for (line, expected) in cases {
            assert_eq!(
                super::super::step(step, &line).expect("json"),
                expected,
                "{line}"
            );
        }
        assert!(super::super::step(step, "not json").is_err());
    }

    #[test]
    fn a_claude_prompt_run_has_no_tools_session_or_settings() {
        let args = argv(&prompt_command(
            Path::new("claude"),
            Path::new("/run"),
            None,
            AnswerShape::Text,
        ));

        for expected in [
            ["--output-format", "json"],
            ["--json-schema", AnswerShape::Text.schema()],
            ["--tools", ""],
        ] {
            assert!(args.windows(2).any(|pair| pair == expected), "{args:?}");
        }
        for flag in [
            "--no-session-persistence",
            "--restricted",
            "--strict-mcp-config",
        ] {
            assert!(args.contains(&flag.to_owned()), "{args:?}");
        }
        assert!(!args.contains(&"--resume".to_owned()), "{args:?}");
    }

    #[test]
    fn a_claude_prompt_run_reads_the_structured_output() {
        let stdout = r#"{"type":"result","subtype":"success","is_error":false,"result":"{\"text\":\"ignored\"}","structured_output":{"text":"Send it by Friday."},"session_id":"s"}"#;

        let answer = parse_prompt(stdout, AnswerShape::Text).expect("text");
        assert_eq!(answer.text, "Send it by Friday.");
    }

    #[test]
    fn a_claude_note_asks_for_a_title_and_reads_it() {
        let args = argv(&prompt_command(
            Path::new("claude"),
            Path::new("/run"),
            None,
            AnswerShape::TitledText,
        ));
        let schema = ["--json-schema", AnswerShape::TitledText.schema()];
        assert!(args.windows(2).any(|pair| pair == schema), "{args:?}");

        let stdout = r#"{"type":"result","is_error":false,"structured_output":{"text":"Ship it.","title":"Friday release"}}"#;
        let answer = parse_prompt(stdout, AnswerShape::TitledText).unwrap();
        assert_eq!(answer.text, "Ship it.");
        assert_eq!(answer.title.as_deref(), Some("Friday release"));
    }

    #[test]
    fn a_claude_prompt_run_without_an_answer_fails() {
        for stdout in [
            r#"{"type":"result","is_error":false,"result":"Sure! Here it is."}"#,
            r#"{"type":"result","is_error":false,"structured_output":{"text":"ok","extra":1}}"#,
            r#"{"type":"system"}"#,
            "",
        ] {
            assert!(
                matches!(
                    parse_prompt(stdout, AnswerShape::Text),
                    Err(AssistantError::Malformed(_))
                ),
                "{stdout}"
            );
        }
    }

    #[test]
    fn claude_initialization_keeps_models_and_ignores_other_events_and_account_data() {
        let models = parse_models(
                concat!(
                    "{\"type\":\"system\",\"subtype\":\"init\"}\n",
                    "{\"type\":\"control_response\",\"response\":{\"request_id\":\"another-request\",\"subtype\":\"error\"}}\n",
                    "{\"type\":\"control_response\",\"response\":{\"request_id\":\"aria-model-list\",\"subtype\":\"success\",\"response\":{\"account\":\"private\",\"models\":[{\"value\":\"default\",\"displayName\":\"Default\"},{\"value\":\"opus\",\"displayName\":\"Opus\",\"resolvedModel\":\"ignored\"}]}}}\n",
                ),
            )
            .unwrap();
        assert_eq!(
            models,
            vec![AssistantModel {
                id: "opus".into(),
                name: "Opus".into()
            }]
        );
    }

    #[test]
    fn claude_discovery_requires_a_successful_initialization_response() {
        for stdout in [
            "not JSON",
            r#"{"type":"system"}"#,
            r#"{"type":"control_response","response":{"request_id":"aria-model-list","subtype":"error","error":"private"}}"#,
            r#"{"type":"control_response","response":{"request_id":"aria-model-list","subtype":"success","response":{}}}"#,
            r#"{"type":"control_response","response":{"request_id":"aria-model-list","subtype":"success","response":"private"}}"#,
        ] {
            let error = parse_models(stdout).unwrap_err().to_string();
            assert!(!error.contains("private"));
        }
    }
}
