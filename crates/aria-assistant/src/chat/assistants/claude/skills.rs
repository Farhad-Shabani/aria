use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_primitives::private_fs;
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use tempfile::TempDir;

const MAX_ENTRIES: usize = 256;
const MAX_SKILL_BYTES: u64 = 64 * 1024;
const MAX_SETTINGS_BYTES: u64 = 512 * 1024;
const PREPARATION_LIMIT: Duration = Duration::from_secs(1);

// Restricted Claude skips personal skills. Only attach a complete, private
// snapshot: a plugin can otherwise start hooks and servers of its own.
#[must_use = "keep the skill directory alive until Claude exits"]
pub(super) fn attach(
    command: &mut Command,
    timeout: Duration,
    cancel: &CancelToken,
) -> Option<TempDir> {
    let deadline = Instant::now() + timeout.min(PREPARATION_LIMIT);
    let config = config_directory(command)?;
    let workdir = command.get_current_dir()?;
    let snapshot = match prepare(&config, workdir, deadline, cancel) {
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

fn config_directory(command: &Command) -> Option<PathBuf> {
    let variable = |key: &str| {
        command
            .get_envs()
            .find(|(name, _)| *name == key)
            .and_then(|(_, value)| value.map(Path::new))
    };
    let config = match variable("CLAUDE_CONFIG_DIR") {
        Some(path) => path.to_owned(),
        None => variable("HOME")?.join(".claude"),
    };
    config.is_absolute().then_some(config)
}

fn prepare(
    config: &Path,
    workdir: &Path,
    deadline: Instant,
    cancel: &CancelToken,
) -> io::Result<Option<TempDir>> {
    let stopped = || cancel.is_cancelled() || Instant::now() >= deadline;
    let skills = config.join("skills");
    if stopped() || !skills.try_exists()? {
        return Ok(None);
    }
    trusted_directory(config)?;
    let skills = trusted_directory(&skills)?;
    let synced = skills.join("synced");
    let mut visibility = BTreeMap::new();
    for directory in [config, &workdir.join(".claude")] {
        for filename in ["settings.json", "settings.local.json"] {
            if stopped() {
                return Ok(None);
            }
            restrict(&mut visibility, &directory.join(filename))?;
        }
    }

    let mut snapshot = None;
    for (index, entry) in fs::read_dir(&skills)?.enumerate() {
        if stopped() || index >= MAX_ENTRIES {
            return Ok(None);
        }
        let entry = entry?;
        let filename = entry.file_name();
        let Some(name) = filename.to_str().filter(|name| valid_name(name)) else {
            continue;
        };
        let limit = visibility.get(name).copied().unwrap_or(Visibility::On);
        if limit == Visibility::Off {
            continue;
        }
        let Ok(directory) = trusted_directory(&entry.path()) else {
            continue;
        };
        // Dotfile managers commonly link each skill folder. Never follow a
        // link at SKILL.md or copy anything else from the linked directory.
        if directory.starts_with(&synced) {
            continue;
        }
        let Ok(text) = read_file(&directory.join("SKILL.md"), MAX_SKILL_BYTES) else {
            continue;
        };
        let Some(instructions) = instructions(name, &text, limit) else {
            continue;
        };
        if stopped() {
            return Ok(None);
        }
        let plugin = match &snapshot {
            Some(plugin) => plugin,
            None => snapshot.insert(create_plugin()?),
        };
        let target = plugin.path().join("skills").join(name);
        fs::create_dir(&target)?;
        private_fs::create_file(&target.join("SKILL.md"))?.write_all(instructions.as_bytes())?;
    }
    Ok(snapshot.filter(|_| !stopped()))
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

fn trusted_directory(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || !trusted(&metadata) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(path)
}

fn trusted(metadata: &fs::Metadata) -> bool {
    metadata.uid() == rustix::process::getuid().as_raw() && metadata.mode() & 0o022 == 0
}

fn read_file(path: &Path, limit: u64) -> io::Result<String> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty())?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || !trusted(&metadata) || metadata.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(text)
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
enum Visibility {
    On,
    NameOnly,
    UserInvocableOnly,
    Off,
}

#[derive(Deserialize)]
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
fn restrict(visibility: &mut BTreeMap<String, Visibility>, path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let text = read_file(&path.canonicalize()?, MAX_SETTINGS_BYTES)?;
    let settings: Settings = serde_json::from_str(&text).map_err(|_| io::ErrorKind::InvalidData)?;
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
        if let Some(name) = rule
            .strip_prefix("Skill(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let name = name.strip_prefix("aria:").unwrap_or(name);
            if valid_name(name) {
                visibility.insert(name.to_owned(), Visibility::Off);
                continue;
            }
        }
        if rule.starts_with("Skill") {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "synced"
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Header {
    name: Option<String>,
    description: Option<String>,
    argument_hint: Option<ArgumentHint>,
    #[serde(default)]
    disable_model_invocation: bool,
    user_invocable: Option<bool>,
    #[serde(rename = "allowed-tools")]
    _discarded: Option<serde::de::IgnoredAny>,
}

// An unquoted hint such as [topic] is a list in YAML.
#[derive(Deserialize)]
#[serde(untagged)]
enum ArgumentHint {
    Text(String),
    List(Vec<String>),
}

fn split_header(text: &str) -> Option<(Header, &str)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return Some((Header::default(), text));
    }
    let mut end = first.len();
    for line in lines {
        if line.trim_end() == "---" {
            let header = serde_saphyr::from_str(&text[first.len()..end]).ok()?;
            return Some((header, &text[end + line.len()..]));
        }
        end += line.len();
    }
    None
}

fn instructions(name: &str, text: &str, limit: Visibility) -> Option<String> {
    let (header, body) = split_header(text.trim_start_matches('\u{feff}'))?;
    if header
        .name
        .as_deref()
        .is_some_and(|declared| declared != name)
        || body.trim().is_empty()
        || text.contains("!`")
        || text.contains("```!")
    {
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
    use std::os::unix::fs::symlink;

    use super::super::{PROGRAM, chat_command};
    use super::*;
    use crate::chat::SessionSpec;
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
    fn a_resumed_turn_retains_the_chat_limits_and_sees_edited_instructions() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let file = home.join(".claude/skills/brief/SKILL.md");
        let cancel = CancelToken::never();
        for (resume, words) in [(None, "One sentence."), (Some("turn"), "Two sentences.")] {
            write(&file, words);
            let mut command = chat_command(
                Path::new(PROGRAM.binary),
                SessionSpec {
                    workdir: home,
                    model_id: None,
                    resume,
                },
            );
            command.env("CLAUDE_CONFIG_DIR", home.join(".claude"));
            let _plugin = attach(&mut command, PREPARATION_LIMIT, &cancel).unwrap();
            let args: Vec<_> = command.get_args().collect();
            let value = |key: &str| args.windows(2).find(|pair| pair[0] == key).unwrap()[1];
            let path = Path::new(value("--plugin-dir")).join("skills/brief/SKILL.md");
            assert!(fs::read_to_string(path).unwrap().ends_with(words));
            assert!(args.iter().any(|arg| *arg == "--restricted"));
            assert!(args.iter().any(|arg| *arg == "--strict-mcp-config"));
            assert_eq!(value("--tools"), "Read,Glob,Grep,Skill");
            let settings: serde_json::Value =
                serde_json::from_str(value("--settings").to_str().unwrap()).unwrap();
            assert_eq!(settings["disableAllHooks"], true);
            assert_eq!(settings["disableSkillShellExecution"], true);
        }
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
            |_| {},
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
