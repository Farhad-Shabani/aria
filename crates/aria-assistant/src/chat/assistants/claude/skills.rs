use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use aria_primitives::private_fs;
use serde::Deserialize;
use tempfile::TempDir;

use crate::chat::assistants::skills::{
    self, ArgumentHint, MAX_SKILL_BYTES, Scan, read_file, trusted_directory, valid_name,
};

const MAX_GIT_POINTER_BYTES: u64 = 4096;

// Restricted Claude skips personal skills. Only attach a complete, private
// snapshot: a plugin can otherwise start hooks and servers of its own.
#[must_use = "keep the skill directory alive until Claude exits"]
pub(super) fn attach(
    command: &mut Command,
    timeout: Duration,
    cancel: &CancelToken,
) -> Option<TempDir> {
    let home = variable(command, "HOME")?;
    let config =
        variable(command, "CLAUDE_CONFIG_DIR").map_or_else(|| home.join(".claude"), Path::to_owned);
    let workdir = command.get_current_dir()?;
    let snapshot = match Scan::new(timeout, cancel)
        .and_then(|mut scan| prepare(&mut scan, &config, home, workdir))
    {
        Ok(snapshot) => snapshot?,
        Err(error) => {
            tracing::warn!(kind = ?error.kind(), "skipping Claude's personal skills");
            return None;
        }
    };
    command
        .args([
            "--settings",
            r#"{"disableAllHooks":true,"disableSkillShellExecution":true}"#,
            "--plugin-dir",
        ])
        .arg(snapshot.path());
    Some(snapshot)
}

fn variable<'a>(command: &'a Command, key: &str) -> Option<&'a Path> {
    command
        .get_envs()
        .find(|(name, _)| *name == key)
        .and_then(|(_, value)| value.map(Path::new))
}

fn prepare(
    scan: &mut Scan<'_>,
    config: &Path,
    home: &Path,
    workdir: &Path,
) -> io::Result<Option<TempDir>> {
    let Some(config) = scan.local(config)? else {
        return Ok(None);
    };
    if !trusted_directory(&config) {
        return Ok(None);
    }
    let Some(root) = scan.local(&config.join("skills"))? else {
        return Ok(None);
    };
    let synced = root.join("synced");
    let mut visibility = BTreeMap::new();
    for directory in [&config, &workdir.join(".claude")] {
        for filename in ["settings.json", "settings.local.json"] {
            restrict(&mut visibility, scan.settings(&directory.join(filename))?)?;
        }
    }
    if let Some(root) = checkout(scan, home, workdir)? {
        restrict(
            &mut visibility,
            scan.settings(&root.join(".claude/settings.local.json"))?,
        )?;
    }

    let mut snapshot = None;
    scan.visit(&root, |name, path| {
        if name == "synced" || path.starts_with(&synced) {
            return Ok(());
        }
        let limit = visibility.get(name).copied().unwrap_or(Visibility::On);
        if limit == Visibility::Off {
            return Ok(());
        }
        let Ok(text) = read_file(path, MAX_SKILL_BYTES) else {
            return Ok(());
        };
        let Some(instructions) = instructions(name, &text, limit) else {
            return Ok(());
        };
        let plugin = match &snapshot {
            Some(plugin) => plugin,
            None => snapshot.insert(create_plugin()?),
        };
        let target = plugin.path().join("skills").join(name);
        fs::create_dir(&target)?;
        private_fs::create_file(&target.join("SKILL.md"))?.write_all(instructions.as_bytes())
    })?;
    Ok(snapshot)
}

// Claude also reads local settings at the main checkout, even when launched
// in a linked worktree. Shared settings.json stays relative to the launch folder.
fn checkout(scan: &Scan<'_>, home: &Path, workdir: &Path) -> io::Result<Option<PathBuf>> {
    let Some(start) = scan.local(workdir)? else {
        return Ok(None);
    };
    let home = scan.local(home)?;
    for root in start.ancestors() {
        if Some(root) == home.as_deref() {
            break;
        }
        let Some(git) = scan.local(&root.join(".git"))? else {
            continue;
        };
        let checkout = if git.is_dir() {
            if !trusted_directory(&git) {
                break;
            }
            root.to_owned()
        } else {
            let pointer = read_file(&git, MAX_GIT_POINTER_BYTES)?;
            let Some(target) = pointer.trim().strip_prefix("gitdir: ") else {
                break;
            };
            let Some(own) = scan.local(&root.join(target))? else {
                break;
            };
            let Some(common) = scan.local(&own.join("commondir"))? else {
                break;
            };
            let path = read_file(&common, MAX_GIT_POINTER_BYTES)?;
            let Some(mut shared) = scan.local(&own.join(path.trim()))? else {
                break;
            };
            if !shared.ends_with(".git") || !trusted_directory(&shared) {
                break;
            }
            shared.pop();
            shared
        };
        if checkout != start && Some(&checkout) != home.as_ref() && trusted_directory(&checkout) {
            return Ok(Some(checkout));
        }
        break;
    }
    Ok(None)
}

fn create_plugin() -> io::Result<TempDir> {
    let plugin = tempfile::Builder::new()
        .prefix("aria-skills-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let manifest = plugin.path().join(".claude-plugin");
    fs::create_dir(&manifest)?;
    private_fs::create_file(&manifest.join("plugin.json"))?.write_all(br#"{"name":"aria"}"#)?;
    fs::create_dir(plugin.path().join("skills"))?;
    Ok(plugin)
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
enum Visibility {
    On,
    NameOnly,
    UserInvocableOnly,
    Off,
}

#[derive(Default, Deserialize)]
struct Settings {
    #[serde(default, rename = "skillOverrides")]
    overrides: BTreeMap<String, Visibility>,
    #[serde(default)]
    permissions: Permissions,
}

#[derive(Default, Deserialize)]
struct Permissions {
    #[serde(default)]
    deny: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
}

// Restricted mode ignores settings files, and plugin names have a prefix.
// Project settings may narrow personal visibility but never expand it.
fn restrict(visibility: &mut BTreeMap<String, Visibility>, settings: Settings) -> io::Result<()> {
    for (name, limit) in settings.overrides {
        let name = name.strip_prefix("aria:").unwrap_or(&name);
        let current = visibility.entry(name.to_owned()).or_insert(Visibility::On);
        *current = (*current).max(limit);
    }
    for rule in settings
        .permissions
        .deny
        .iter()
        .chain(&settings.permissions.ask)
    {
        let (tool, scope) = rule.trim().split_once('(').unwrap_or((rule.trim(), ""));
        let tool = glob::Pattern::new(tool.trim()).map_err(|_| io::ErrorKind::InvalidData)?;
        if !tool.matches("Skill") {
            continue;
        }
        let scope = scope
            .strip_suffix(')')
            .ok_or(io::ErrorKind::PermissionDenied)?;
        let scope = scope.strip_prefix("skill:").unwrap_or(scope);
        if scope == "aria *" {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let name = scope.strip_suffix(" *").unwrap_or(scope);
        let name = name.strip_prefix("aria:").unwrap_or(name);
        if !valid_name(name) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        visibility.insert(name.to_owned(), Visibility::Off);
    }
    Ok(())
}

fn instructions(name: &str, text: &str, limit: Visibility) -> Option<String> {
    let (header, body) = skills::parse(name, text)?;
    if header.disable_slash_command.is_some() {
        return None;
    }
    let manual = header.disable_model_invocation || limit == Visibility::UserInvocableOnly;
    let invocable = header.user_invocable.unwrap_or(true);
    if manual && !invocable {
        return None;
    }
    let description = if limit == Visibility::NameOnly {
        name
    } else {
        header
            .description
            .as_deref()
            .or_else(|| body.lines().find(|line| !line.trim().is_empty()))?
    };
    let description = serde_json::to_string(description).ok()?;
    let mut output = format!("---\nname: {name}\ndescription: {description}\n");
    if limit != Visibility::NameOnly
        && let Some(hint) = header.argument_hint
    {
        let hint = match hint {
            ArgumentHint::Text(text) => text,
            ArgumentHint::List(items) => format!("[{}]", items.join(", ")),
        };
        output.push_str("argument-hint: ");
        output.push_str(&serde_json::to_string(&hint).ok()?);
        output.push('\n');
    }
    if manual {
        output.push_str("disable-model-invocation: true\n");
    }
    if !invocable {
        output.push_str("user-invocable: false\n");
    }
    output.push_str("---\n");
    output.push_str(body);
    Some(output)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, symlink};

    use super::super::{PROGRAM, chat_command};
    use super::*;
    use crate::chat::SessionSpec;
    use crate::chat::assistants::skills::PREPARATION_LIMIT;
    use crate::chat::process::run_cli;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn chat(home: &Path) -> Command {
        let mut command = chat_command(
            Path::new(PROGRAM.binary),
            SessionSpec {
                workdir: &home.join("project"),
                model_id: None,
                resume: None,
            },
        );
        command.env("HOME", home).env_remove("CLAUDE_CONFIG_DIR");
        command
    }

    fn snapshot(home: &Path) -> Option<TempDir> {
        attach(&mut chat(home), PREPARATION_LIMIT, &CancelToken::never())
    }

    #[test]
    fn a_linked_skill_keeps_its_instructions_but_not_its_tool_grants_or_scripts() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let source = home.join("dotfiles/draft");
        write(
            &source.join("SKILL.md"),
            "---\nname: draft\ndescription: >-\n  Draft a\n  short reply.\nargument-hint: [topic | text]\nallowed-tools: [Bash, Agent]\n---\nWrite to $ARGUMENTS.",
        );
        write(&source.join("script"), "not for Claude");
        let config = home.join("custom");
        fs::create_dir_all(config.join("skills")).unwrap();
        symlink(&source, config.join("skills/draft")).unwrap();
        let mut command = chat(home);
        command.env("CLAUDE_CONFIG_DIR", config);
        let plugin = attach(&mut command, PREPARATION_LIMIT, &CancelToken::never()).unwrap();
        let path = plugin.path().to_owned();
        let skill = path.join("skills/draft/SKILL.md");
        let text = fs::read_to_string(&skill).unwrap();
        assert!(text.contains("Draft a short reply."));
        assert!(text.contains(r#"argument-hint: "[topic | text]""#));
        assert!(text.ends_with("Write to $ARGUMENTS."));
        assert!(!text.contains("Bash"));
        assert!(!skill.with_file_name("script").exists());
        assert_eq!(skill.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o700);
        drop(plugin);
        assert!(!path.exists());
        assert!(source.join("SKILL.md").exists());
    }

    #[test]
    fn settings_can_only_narrow_what_claude_sees_on_each_turn() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let config = home.join(".claude");
        let project = home.join("project/.claude");
        for name in ["draft", "brief", "notes", "denied"] {
            write(
                &config.join("skills").join(name).join("SKILL.md"),
                "---\ndescription: Private details\nargument-hint: private\n---\nAnswer.",
            );
        }
        write(
            &config.join("settings.json"),
            r#"{"skillOverrides":{"brief":"name-only","notes":"off"},"permissions":{"deny":["Skill(denied)"]}}"#,
        );
        write(
            &project.join("settings.json"),
            r#"{"skillOverrides":{"notes":"on","draft":"user-invocable-only"}}"#,
        );
        let plugin = snapshot(home).unwrap();
        let skills = plugin.path().join("skills");
        assert!(!skills.join("notes").exists());
        assert!(!skills.join("denied").exists());
        let brief = fs::read_to_string(skills.join("brief/SKILL.md")).unwrap();
        assert!(!brief.to_lowercase().contains("private"));
        let draft = fs::read_to_string(skills.join("draft/SKILL.md")).unwrap();
        assert!(draft.contains("disable-model-invocation: true"));

        let local = project.join("settings.local.json");
        write(
            &local,
            r#"{"skillOverrides":{"draft":"off","brief":"off"}}"#,
        );
        assert!(snapshot(home).is_none());
        write(&local, "not settings");
        assert!(snapshot(home).is_none());
        write(&local, "{}");
        assert!(snapshot(home).is_some());
    }

    #[test]
    fn skill_rules_hide_only_their_targets() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        for name in ["draft", "deploy", "review", "publish"] {
            write(
                &home.join(".claude/skills").join(name).join("SKILL.md"),
                "Test.",
            );
        }
        let settings = home.join(".claude/settings.json");
        write(
            &settings,
            r#"{"permissions":{
            "deny":["Skill(deploy *)","Skill(skill:review)","mcp__*"],
            "ask":["Skill(aria:publish)"]
        }}"#,
        );
        let plugin = snapshot(home).unwrap();
        let skills = plugin.path().join("skills");
        assert!(skills.join("draft/SKILL.md").is_file());
        assert_eq!(fs::read_dir(skills).unwrap().count(), 1);
        for (key, rule) in [("deny", "*"), ("ask", "Ski*"), ("deny", "Skill(aria *)")] {
            write(
                &settings,
                &format!(r#"{{"permissions":{{"{key}":["{rule}"]}}}}"#),
            );
            assert!(snapshot(home).is_none(), "{rule}");
        }
    }

    #[test]
    fn nested_chats_and_worktrees_respect_main_checkout_local_settings() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        for name in ["draft", "hidden", "local"] {
            write(
                &home.join(".claude/skills").join(name).join("SKILL.md"),
                "Test.",
            );
        }
        let main = home.join("main");
        write(
            &main.join(".claude/settings.local.json"),
            r#"{"skillOverrides":{"hidden":"off"}}"#,
        );
        write(
            &main.join(".claude/settings.json"),
            r#"{"skillOverrides":{"draft":"off"}}"#,
        );
        write(&main.join(".git/worktrees/branch/commondir"), "../..\n");
        let branch = home.join("branch");
        write(
            &branch.join(".git"),
            "gitdir: ../main/.git/worktrees/branch\n",
        );
        for workdir in [main.join("src"), branch.clone(), branch.join("src")] {
            write(
                &workdir.join(".claude/settings.local.json"),
                r#"{"permissions":{"deny":["Skill(local)"]}}"#,
            );
            let mut command = chat(home);
            command.current_dir(&workdir);
            let plugin = attach(&mut command, PREPARATION_LIMIT, &CancelToken::never()).unwrap();
            let skills = plugin.path().join("skills");
            assert!(skills.join("draft/SKILL.md").is_file());
            assert!(!skills.join("local").exists());
            assert!(!skills.join("hidden").exists());
        }
        Ok(())
    }

    #[test]
    fn unsafe_or_unsupported_skills_do_not_hide_an_eligible_neighbor() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let skills = home.join(".claude/skills");
        for (name, text) in [
            ("synced", "Not a local skill."),
            (".trash", "Deleted."),
            ("shell", "Run !`printf hello`"),
            ("fence", "```!\nprintf hello\n```"),
            ("hooks", "---\nhooks: {}\n---\nWith hooks."),
            ("fork", "---\ncontext: fork\n---\nWith agents."),
            ("paths", "---\npaths: src/**\n---\nScoped."),
            ("broken", "---\ndescription: [\n---\nInvalid."),
            ("alias", "---\nname: other\n---\nNot the folder name."),
            (
                "manual",
                "---\r\ndisable-model-invocation: true\r\n---\r\nExplain.",
            ),
        ] {
            write(&skills.join(name).join("SKILL.md"), text);
        }
        write(
            &skills.join("large/SKILL.md"),
            &"x".repeat(MAX_SKILL_BYTES as usize + 1),
        );
        fs::create_dir(skills.join("link")).unwrap();
        symlink(skills.join("manual/SKILL.md"), skills.join("link/SKILL.md")).unwrap();
        write(
            &skills.join("synced/private/SKILL.md"),
            "Not a local skill.",
        );
        symlink(skills.join("synced/private"), skills.join("indirect")).unwrap();
        write(
            &home.join("project/.claude/skills/project/SKILL.md"),
            "Project",
        );
        let plugin = snapshot(home).unwrap();
        let kept = plugin.path().join("skills");
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 1);
        let manual = fs::read_to_string(kept.join("manual/SKILL.md")).unwrap();
        assert!(manual.contains("disable-model-invocation: true"));
    }

    #[test]
    fn cancellation_and_expired_budgets_never_attach_a_partial_plugin() {
        let root = tempfile::tempdir().unwrap();
        write(
            &root.path().join(".claude/skills/example/SKILL.md"),
            "Test.",
        );
        let mut command = chat(root.path());
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(attach(&mut command, PREPARATION_LIMIT, &cancelled).is_none());
        assert!(attach(&mut command, Duration::ZERO, &CancelToken::never()).is_none());
        assert!(!command.get_args().any(|arg| arg == "--plugin-dir"));
    }

    #[test]
    fn a_resumed_turn_retains_the_chat_limits_and_sees_edited_instructions() -> anyhow::Result<()> {
        use crate::chat::cli_child::testing::fake_executable;
        use crate::chat::{Assistant, CliAssistant, Session, Step, StepSink};
        use aria_settings::config::AssistantId;

        struct NoSteps;
        impl StepSink for NoSteps {
            fn step(&mut self, step: Step) {
                panic!("unexpected step: {step:?}");
            }
        }
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let binary = fake_executable(
            &home,
            "claude",
            r#"
set -eu
cat >/dev/null
printf '%s\n' "$@" > "$0.args"
while [ "$1" != --plugin-dir ]; do shift; done
answer=$(tail -n 1 "$2/skills/brief/SKILL.md")
printf '{"type":"result","is_error":false,"result":"%s","session_id":"turn"}\n' "$answer"
"#,
        );
        let assistant = CliAssistant::for_id(AssistantId::ClaudeCode, &home, &home)
            .unwrap()
            .with_binary(binary);
        let mut session = assistant.open(SessionSpec {
            workdir: &home,
            model_id: None,
            resume: None,
        });
        let file = home.join(".claude/skills/brief/SKILL.md");
        let cancel = CancelToken::never();
        for (resume, words) in [(None, "One sentence."), (Some("turn"), "Two sentences.")] {
            write(&file, words);
            assert_eq!(session.resume_id(), resume);
            assert_eq!(
                session.prompt("Explain", &mut NoSteps, &cancel, Duration::from_secs(5))?,
                words
            );
            let log = fs::read_to_string(home.join("claude.args"))?;
            let args: Vec<_> = log.lines().collect();
            let value = |key: &str| args.windows(2).find(|pair| pair[0] == key).unwrap()[1];
            assert!(!Path::new(value("--plugin-dir")).exists());
            assert!(args.contains(&"--restricted"));
            assert!(args.contains(&"--strict-mcp-config"));
            assert_eq!(value("--tools"), "Read,Glob,Grep,Skill");
            let settings: serde_json::Value = serde_json::from_str(value("--settings"))?;
            assert_eq!(settings["disableAllHooks"], true);
            assert_eq!(settings["disableSkillShellExecution"], true);
        }
        Ok(())
    }

    #[test]
    #[ignore = "live: asks the installed Claude CLI for its command list, without a model turn"]
    fn restricted_claude_lists_only_eligible_personal_skills() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        write(&home.join(".claude/skills/example/SKILL.md"), "Explain.");
        write(&home.join(".claude/skills/hidden/SKILL.md"), "Hidden.");
        write(
            &home.join("project/.claude/settings.local.json"),
            r#"{"skillOverrides":{"hidden":"off"}}"#,
        );
        write(
            &home.join("project/.claude/skills/checkout/SKILL.md"),
            "Project.",
        );
        let mut command = chat(home);
        command
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .args(["--no-session-persistence", "--input-format", "stream-json"]);
        let cancel = CancelToken::never();
        let _plugin = attach(&mut command, PREPARATION_LIMIT, &cancel).unwrap();
        let output = run_cli(
            &mut command,
            "{\"type\":\"control_request\",\"request_id\":\"skills\",\"request\":{\"subtype\":\"initialize\",\"hooks\":{}}}\n",
            None,
            &cancel,
            Duration::from_secs(20),
        )
        .unwrap();
        let response = output
            .stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|row| row["type"] == "control_response")
            .unwrap();
        let commands = response["response"]["response"]["commands"]
            .as_array()
            .unwrap();
        let names: Vec<_> = commands.iter().filter_map(|c| c["name"].as_str()).collect();
        assert!(names.contains(&"aria:example"));
        assert!(!names.contains(&"aria:hidden"));
        assert!(!names.contains(&"checkout"));
    }
}
