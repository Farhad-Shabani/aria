use std::collections::{HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use aria_kit::cancel::CancelToken;
use serde::Deserialize;

use crate::chat::{AssistantError, Step, assistants::skills};

const MAX_SCAN_DEPTH: usize = 6;

pub(in crate::chat::assistants) fn catalog(
    home: &Path,
    user_home: &Path,
    cancel: &CancelToken,
) -> Result<Vec<(String, PathBuf)>, AssistantError> {
    skills::catalog(cancel, |scan, entries| {
        let rules = rules(home, scan)?;
        let mut visited = HashSet::new();
        // Prefer personal skills over the legacy Codex directory at equal depth.
        let mut pending = VecDeque::from([
            (user_home.join(".agents/skills"), 0),
            (home.join("skills"), 0),
        ]);
        while let Some((root, depth)) = pending.pop_front() {
            if visited.contains(&root) {
                continue;
            }
            let mut children = Vec::new();
            scan.visit(&root, |name, path| {
                if path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                    && depth + 1 < MAX_SCAN_DEPTH
                    && let Some(dir) = path.parent()
                {
                    children.push(dir.to_owned());
                } else if let Some(skill) = eligible_name(name, path, &rules) {
                    entries.push((skill, path.to_owned()));
                }
                Ok(())
            })?;
            children.sort_unstable();
            pending.extend(children.into_iter().map(|dir| (dir, depth + 1)));
            visited.insert(root);
        }
        Ok(())
    })
}

fn eligible_name(name: &str, path: &Path, rules: &[Rule]) -> Option<String> {
    // Codex ends a linked skill mention at the first closing parenthesis.
    if path
        .to_str()?
        .chars()
        .any(|ch| ch == ')' || ch.is_control())
    {
        return None;
    }
    let rule = rules.iter().rev().find(|rule| rule.matches(name, path));
    if !mentionable(name) || rule.is_some_and(|rule| !rule.enabled) {
        return None;
    }
    let text = skills::read_file(path, skills::MAX_SKILL_BYTES).ok()?;
    let (header, _) = skills::parse(name, &text)?;
    if header.user_invocable == Some(false)
        || header.disable_slash_command == Some(true)
        || header.description?.trim().is_empty()
    {
        return None;
    }
    Some(header.name.unwrap_or_else(|| name.to_owned()))
}

// Codex treats these $names as environment variables, even in lowercase.
fn mentionable(name: &str) -> bool {
    !matches!(
        name,
        "path"
            | "home"
            | "user"
            | "shell"
            | "pwd"
            | "tmpdir"
            | "temp"
            | "tmp"
            | "lang"
            | "term"
            | "xdg_config_home"
    )
}

#[derive(Deserialize)]
struct Rule {
    path: Option<PathBuf>,
    name: Option<String>,
    enabled: bool,
}

impl Rule {
    fn matches(&self, name: &str, path: &Path) -> bool {
        match (&self.name, &self.path) {
            (Some(selector), None) => selector.trim() == name,
            (None, Some(selector)) => selector == path,
            _ => false,
        }
    }
}

fn rules(home: &Path, scan: &skills::Scan<'_>) -> io::Result<Vec<Rule>> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(default)]
        skills: Skills,
    }
    #[derive(Default, Deserialize)]
    struct Skills {
        #[serde(default)]
        config: Vec<Rule>,
    }

    let Some(path) = scan.local(&home.join("config.toml"))? else {
        return Ok(Vec::new());
    };
    let text = skills::read_file(&path, skills::MAX_SETTINGS_BYTES)?;
    let config: Config = toml_edit::de::from_str(&text).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut rules = config.skills.config;
    for rule in &mut rules {
        if let (None, Some(path)) = (&rule.name, &rule.path)
            && path.is_absolute()
        {
            rule.path = scan.local(path)?;
        }
    }
    Ok(rules)
}

// Codex reports command results, not skill calls. Match the returned instructions
// to a single skill path without guessing which shell or reader produced them.
pub(super) fn read_step(line: &str, home: &Path) -> Option<Step> {
    #[derive(Deserialize)]
    struct Completed {
        item: CommandResult,
    }
    #[derive(Deserialize)]
    struct CommandResult {
        status: String,
        exit_code: i32,
        command: String,
        aggregated_output: String,
    }
    if !line.contains("SKILL.md") {
        return None;
    }
    let Completed { item } = serde_json::from_str(line).ok()?;
    if item.status != "completed"
        || item.exit_code != 0
        || item.aggregated_output.len() as u64 > skills::MAX_SKILL_BYTES
    {
        return None;
    }
    let (folder, tail) = item.command.split_once("/SKILL.md")?;
    if folder.contains(['\n', ';', '|', '&', '<', '>', '`', '$'])
        || !tail.trim_matches([' ', '\'', '"']).is_empty()
    {
        return None;
    }
    let (owner, name) = folder.rsplit_once("/skills/")?;
    let in_codex_home = home.is_absolute()
        && home.to_str().is_some_and(|path| {
            owner
                .strip_suffix(path)
                .is_some_and(|prefix| prefix.ends_with([' ', '\'', '"']))
        });
    if !(owner.ends_with("/.agents") || in_codex_home) || !skills::valid_name(name) {
        return None;
    }
    let (header, _) = skills::parse(name, &item.aggregated_output)?;
    header.name.map(|name| Step::skill(&name))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::chat::{CliAssistant, CliConfig};
    use aria_settings::config::AssistantId;

    fn skill(root: &Path, name: &str, header: &str) -> io::Result<()> {
        let dir = root.join(name);
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("SKILL.md"),
            format!("---\n{header}\n---\nInstructions"),
        )
    }

    #[test]
    fn personal_roots_share_only_explicitly_invocable_names() -> io::Result<()> {
        let user = tempfile::tempdir()?;
        let home = user.path().join("custom/codex");
        let personal = user.path().join(".agents/skills");
        let legacy = home.join("skills");
        for root in [&personal, &legacy] {
            skill(root, "draft", "name: draft\ndescription: Write")?;
        }
        skill(&legacy.join("group"), "edit", "description: Edit")?;
        skill(
            &legacy.join("draft/references"),
            "example",
            "description: Example",
        )?;
        skill(
            &personal,
            "brief",
            "description: Brief\ndisable-model-invocation: true",
        )?;
        skill(
            &personal,
            "hidden",
            "description: Hidden\nuser-invocable: false",
        )?;
        skill(
            &personal,
            "quiet",
            "description: Quiet\ndisable-slash-command: true",
        )?;
        skill(&legacy.join(".system"), "bundled", "description: System")?;
        skill(&legacy, "home", "description: Environment variable")?;
        skill(&legacy, "invalid", "name: invalid")?;
        let config = CliConfig {
            codex_home: Some(home),
            ..Default::default()
        };
        let assistant = CliAssistant::for_id(AssistantId::Codex, user.path(), &config).unwrap();
        let cancel = CancelToken::never();
        assert_eq!(
            assistant
                .skill_names::<AssistantError>(|| panic!("no project required"), &cancel)
                .unwrap(),
            ["brief", "draft", "edit"]
        );
        let draft = assistant
            .skill("draft".to_owned(), user.path(), &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(
            draft.prompt("Reply"),
            format!(
                "[$draft]({}/draft/SKILL.md) Reply",
                personal.canonicalize()?.display()
            )
        );
        Ok(())
    }

    #[test]
    fn the_last_name_or_canonical_path_rule_wins_before_deduplication() -> io::Result<()> {
        let user = tempfile::tempdir()?;
        let home = user.path().join(".codex");
        let personal = user.path().join(".agents/skills");
        let legacy = home.join("skills");
        skill(&legacy, "draft", "description: Write")?;
        skill(&personal, "draft", "description: Write")?;
        skill(&legacy, "brief", "description: Summarize")?;
        skill(user.path(), "edit", "description: Edit")?;
        symlink(user.path().join("edit"), personal.join("edit"))?;
        fs::write(
            home.join("config.toml"),
            format!(
                r#"[[skills.config]]
name = "draft"
enabled = false
[[skills.config]]
path = "{}/draft/SKILL.md"
enabled = true
[[skills.config]]
name = "brief"
enabled = false
[[skills.config]]
path = "{}/edit/SKILL.md"
enabled = false"#,
                legacy.display(),
                personal.display(),
            ),
        )?;
        assert_eq!(
            catalog(&home, user.path(), &CancelToken::never()).unwrap(),
            [(
                "draft".to_owned(),
                legacy.canonicalize()?.join("draft/SKILL.md")
            )]
        );
        Ok(())
    }

    #[test]
    fn unreadable_rules_never_reenable_skills() -> io::Result<()> {
        let user = tempfile::tempdir()?;
        let home = user.path().join(".codex");
        skill(&home.join("skills"), "draft", "description: Write")?;
        fs::write(home.join("config.toml"), "[[skills.config]]\nenabled =")?;
        assert!(catalog(&home, user.path(), &CancelToken::never()).is_err());
        Ok(())
    }
}
