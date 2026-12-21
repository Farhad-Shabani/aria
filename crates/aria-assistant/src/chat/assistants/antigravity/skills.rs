use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use serde::Deserialize;
use tempfile::TempDir;

use crate::chat::assistants::skills::{self, MAX_SKILL_BYTES, Scan};
use crate::chat::{AssistantError, Skill};

pub(super) struct Guides {
    directory: TempDir,
    files: Vec<(String, String)>,
}

pub(in crate::chat::assistants) fn names(
    home: &Path,
    cancel: &CancelToken,
) -> Result<Vec<String>, AssistantError> {
    skills::catalog(cancel, |scan, names| {
        visit(home, scan, |name, _, _, invocable| {
            if invocable {
                names.push(name.to_owned());
            }
            Ok(())
        })
    })
}

pub(super) fn prepare(
    home: &Path,
    work: &Path,
    skill: Option<&Skill>,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<Option<Guides>, AssistantError> {
    let selected = skill.map(|skill| skill.name.as_str());
    skills::prepare(super::PROGRAM.binary, selected, timeout, cancel, |scan| {
        let mut directory: Option<TempDir> = None;
        let mut files = Vec::new();
        let mut required = selected;
        visit(home, scan, |name, description, body, invocable| {
            let dir = match &directory {
                Some(dir) => dir,
                None => directory.insert(skills::staging_dir(work, "guides-")?),
            };
            let file = format!("{name}.md");
            skills::write_file(&dir.path().join(&file), body)?;
            files.push((file, description));
            if invocable && required == Some(name) {
                required = None;
            }
            Ok(())
        })?;
        if required.is_some() {
            return Ok(None);
        }
        Ok(directory.map(|directory| Guides { directory, files }))
    })
}

#[derive(Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    exclude: BTreeSet<String>,
}

fn visit(
    home: &Path,
    scan: &mut Scan<'_>,
    mut accept: impl FnMut(&str, String, &str, bool) -> io::Result<()>,
) -> io::Result<()> {
    let manifest: Manifest = scan.settings(&home.join(".gemini/config/skills.json"))?;
    // CLI-only roots take precedence and are exempt from manifest exclusions.
    let roots = [
        (".gemini/antigravity-cli/skills", false),
        (".gemini/skills", false),
        (".gemini/config/skills", true),
        (".agents/skills", true),
    ];
    let mut seen = BTreeSet::new();
    let selected = scan.selected;
    for (root, filtered) in roots {
        scan.visit(&home.join(root), |name, path| {
            if (filtered && manifest.exclude.contains(name)) || seen.contains(name) {
                return Ok(());
            }
            let text = match skills::read_file(path, MAX_SKILL_BYTES) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) if selected == Some(name) => return Err(error),
                result => result,
            };
            // A disabled override shadows a shared skill. An empty folder does not.
            seen.insert(name.to_owned());
            let Ok(text) = text else { return Ok(()) };
            let Some((header, body)) = skills::parse(name, &text) else {
                return Ok(());
            };
            let Some(description) = header.description else {
                return Ok(());
            };
            if header.disable_model_invocation
                || description.trim().is_empty()
                || description.trim().chars().count() > 1024
            {
                return Ok(());
            }
            let invocable = header.user_invocable.unwrap_or(true)
                && !header.disable_slash_command.unwrap_or(false);
            accept(name, description, body, invocable)
        })?;
    }
    Ok(())
}

// Antigravity reuses the original agent on resume, but each turn has a new
// workspace and may have a different set of eligible guides.
pub(super) fn chat_message(guides: Option<&Guides>, input: &str) -> String {
    let mut message = String::from("Aria guides for this turn: ");
    if let Some(guides) = guides {
        writeln!(message, "{:?}", guides.directory.path())
            .expect("writing to a string cannot fail");
        for (file, description) in &guides.files {
            writeln!(message, "- {file}: {:?}", description.trim())
                .expect("writing to a string cannot fail");
        }
    } else {
        message.push_str("none\n");
    }
    message.push('\n');
    message.push_str(input);
    message
}

impl Guides {
    pub(super) fn skill_name(&self, path: &Path) -> Option<&str> {
        let relative = path.strip_prefix(self.directory.path()).ok()?.to_str()?;
        let (file, _) = self.files.iter().find(|(file, _)| file == relative)?;
        file.strip_suffix(".md")
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::super::tests::write_skill;
    use super::*;
    use crate::chat::assistants::skills::PREPARATION_LIMIT;

    fn scan(home: &Path) -> io::Result<Option<Guides>> {
        let work = home.join("work");
        fs::create_dir(&work)?;
        Ok(prepare(home, &work, None, PREPARATION_LIMIT, &CancelToken::never()).unwrap())
    }

    #[test]
    fn manifest_exclusions_apply_only_below_the_cli_roots() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        for (root, name) in [
            (".gemini/antigravity-cli", "draft"),
            (".gemini", "brief"),
            (".gemini/config", "hidden"),
            (".agents", "hidden"),
            (".gemini/config", "other"),
            (".agents", "other"),
            (".agents", "synced"),
        ] {
            write_skill(
                &home.path().join(root).join("skills").join(name),
                &format!("---\ndescription: {name}\n---\n{root}"),
            )?;
        }
        fs::create_dir_all(home.path().join(".gemini/skills/other"))?;
        fs::write(
            home.path().join(".gemini/config/skills.json"),
            r#"{"exclude":["draft","brief","hidden"]}"#,
        )?;
        let guides = scan(home.path())?.unwrap();
        let dir = guides.directory.path();
        assert_eq!(
            fs::read_to_string(dir.join("draft.md"))?,
            ".gemini/antigravity-cli"
        );
        assert_eq!(fs::read_to_string(dir.join("brief.md"))?, ".gemini");
        assert_eq!(fs::read_to_string(dir.join("other.md"))?, ".gemini/config");
        assert_eq!(fs::read_to_string(dir.join("synced.md"))?, ".agents");
        let catalog = chat_message(Some(&guides), "Draft it");
        assert!(!catalog.contains("hidden.md"));
        assert!(!dir.join("hidden.md").exists());
        let assistant = crate::chat::CliAssistant::for_id(
            aria_settings::config::AssistantId::Antigravity,
            home.path(),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(
            assistant
                .skill_names::<AssistantError>(
                    || panic!("no project required"),
                    &CancelToken::never()
                )
                .unwrap(),
            ["brief", "draft", "other", "synced"]
        );
        Ok(())
    }

    #[test]
    fn personal_overrides_shadow_shared_skills_without_enabling_manual_skills() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let shared = home.path().join(".agents/skills");
        let personal = home.path().join(".gemini/config/skills");
        for name in ["draft", "manual"] {
            write_skill(
                &shared.join(name),
                "---\ndescription: Shared instructions\n---\nDo not load.",
            )?;
        }
        write_skill(
            &personal.join("manual"),
            "---\ndescription: Manual\ndisable-model-invocation: true\n---\nManual only.",
        )?;
        write_skill(
            &personal.join("draft"),
            "---\ndescription: Draft a reply\ndisable-slash-command: true\nallowed-tools: Bash\n---\nKeep it short.",
        )?;
        fs::write(personal.join("draft/script"), "not part of the guide")?;
        let source = home.path().join("dotfiles/brief");
        write_skill(
            &source,
            "---\ndescription: Shorten a reply\n---\nSummarize.",
        )?;
        symlink(&source, shared.join("brief"))?;
        let guides = scan(home.path())?.unwrap();
        let dir = guides.directory.path();
        assert_eq!(fs::read_to_string(dir.join("draft.md"))?, "Keep it short.");
        assert_eq!(fs::read_to_string(dir.join("brief.md"))?, "Summarize.");
        assert_eq!(fs::read_dir(dir)?.count(), 2);
        let catalog = chat_message(Some(&guides), "Draft it");
        assert!(catalog.contains("Draft a reply"));
        assert!(!catalog.contains("manual") && !catalog.contains("Keep it short."));
        write_skill(
            &shared.join("auto"),
            "---\ndescription: Automatic\nuser-invocable: false\n---\nAutomatic only.",
        )?;
        assert_eq!(
            names(home.path(), &CancelToken::never()).unwrap(),
            ["brief"]
        );
        Ok(())
    }

    #[test]
    fn a_failed_guide_write_is_not_a_missing_skill() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        write_skill(
            &home.path().join(".agents/skills/draft"),
            "---\ndescription: Draft a reply\n---\nBe brief.",
        )?;
        let work = home.path().join("missing");
        let skill = Skill {
            name: "draft".to_owned(),
            invocation: crate::chat::assistants::Invocation::Antigravity,
            profile: None,
        };
        let cancel = CancelToken::never();
        assert!(matches!(
            prepare(home.path(), &work, Some(&skill), PREPARATION_LIMIT, &cancel),
            Err(AssistantError::SkillPreparation(error)) if error.kind() == io::ErrorKind::NotFound
        ));
        assert!(matches!(
            prepare(home.path(), &work, None, PREPARATION_LIMIT, &cancel),
            Ok(None)
        ));
        Ok(())
    }

    #[test]
    fn an_incomplete_scan_exposes_no_guides() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        write_skill(
            &home.path().join(".gemini/config/skills/brief"),
            "---\ndescription: Brief\n---\nShort.",
        )?;
        fs::create_dir(home.path().join(".agents"))?;
        fs::write(home.path().join(".agents/skills"), "not a directory")?;
        assert!(scan(home.path())?.is_none());
        assert!(names(home.path(), &CancelToken::never()).is_err());
        assert!(fs::read_dir(home.path().join("work"))?.next().is_none());
        Ok(())
    }
}
