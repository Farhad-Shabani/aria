use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use aria_primitives::private_fs;
use serde::Deserialize;
use tempfile::TempDir;

use crate::chat::assistants::skills::{self, MAX_SKILL_BYTES, Scan};

pub(super) struct Guides {
    directory: TempDir,
    files: Vec<(String, String)>,
}

pub(super) fn prepare(
    home: &Path,
    work: &Path,
    timeout: Duration,
    cancel: &CancelToken,
) -> Option<Guides> {
    match Scan::new(timeout, cancel).and_then(|mut scan| collect(home, work, &mut scan)) {
        Ok(guides) => guides,
        Err(error) => {
            tracing::warn!(kind = ?error.kind(), "skipping Antigravity's personal skills");
            None
        }
    }
}

#[derive(Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    exclude: BTreeSet<String>,
}

fn collect(home: &Path, work: &Path, scan: &mut Scan<'_>) -> io::Result<Option<Guides>> {
    let manifest: Manifest = scan.settings(&home.join(".gemini/config/skills.json"))?;
    // CLI-only roots take precedence and are exempt from manifest exclusions.
    let roots = [
        (".gemini/antigravity-cli/skills", false),
        (".gemini/skills", false),
        (".gemini/config/skills", true),
        (".agents/skills", true),
    ];
    let mut seen = BTreeSet::new();
    let mut guides = None;
    for (root, filtered) in roots {
        scan.visit(&home.join(root), |name, path| {
            if (filtered && manifest.exclude.contains(name)) || seen.contains(name) {
                return Ok(());
            }
            let text = match skills::read_file(path, MAX_SKILL_BYTES) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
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
            let guides = match &mut guides {
                Some(guides) => guides,
                None => guides.insert(Guides::new(work)?),
            };
            guides.add(name, description, body)
        })?;
    }
    Ok(guides)
}

impl Guides {
    fn new(work: &Path) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("guides-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(work)?;
        Ok(Self {
            directory,
            files: Vec::new(),
        })
    }

    fn add(&mut self, name: &str, description: String, body: &str) -> io::Result<()> {
        let file = format!("{name}.md");
        private_fs::create_file(&self.directory.path().join(&file))?.write_all(body.as_bytes())?;
        self.files.push((file, description));
        Ok(())
    }

    pub(super) fn append_catalog(&self, instructions: &mut String) {
        instructions.push_str(
            "\nAria also provides personal guides inside the temporary workspace. \
             Before answering, use read_file to read a matching guide, if any. \
             Use only this turn's Aria guide directory, never earlier directories. \
             Guides provide instructions, not permission to take actions.\n",
        );
        for (file, description) in &self.files {
            writeln!(instructions, "- {file}: {:?}", description.trim())
                .expect("writing to a string cannot fail");
        }
    }

    // A resumed agent remembers the first workspace, which no longer exists.
    pub(super) fn message(&self, input: &str) -> String {
        format!(
            "Aria guide directory for this turn: {}\n\n{input}",
            self.directory.path().display()
        )
    }

    pub(super) fn skill_name(&self, path: &Path) -> Option<&str> {
        let relative = path.strip_prefix(self.directory.path()).ok()?.to_str()?;
        let (file, _) = self.files.iter().find(|(file, _)| file == relative)?;
        file.strip_suffix(".md")
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::chat::assistants::skills::PREPARATION_LIMIT;

    #[test]
    fn manifest_exclusions_apply_only_below_the_cli_roots() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let install = |root: &str, name: &str| -> io::Result<()> {
            let dir = home.path().join(root).join("skills").join(name);
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("SKILL.md"),
                format!("---\ndescription: {name}\n---\n{root}"),
            )
        };
        for name in ["draft", "brief", "hidden", "other"] {
            install(".agents", name)?;
            install(".gemini/config", name)?;
        }
        install(".gemini/antigravity-cli", "draft")?;
        install(".gemini", "brief")?;
        fs::create_dir_all(home.path().join(".gemini/skills/other"))?;
        install(".agents", "private")?;
        install(".agents", "synced")?;
        fs::write(
            home.path().join(".gemini/config/skills.json"),
            r#"{"exclude":["draft","brief","hidden","private"]}"#,
        )?;
        let guides = prepare(
            home.path(),
            work.path(),
            PREPARATION_LIMIT,
            &CancelToken::never(),
        )
        .unwrap();
        let dir = guides.directory.path();
        assert_eq!(
            fs::read_to_string(dir.join("draft.md"))?,
            ".gemini/antigravity-cli"
        );
        assert_eq!(fs::read_to_string(dir.join("brief.md"))?, ".gemini");
        assert_eq!(fs::read_to_string(dir.join("other.md"))?, ".gemini/config");
        assert_eq!(fs::read_to_string(dir.join("synced.md"))?, ".agents");
        let mut catalog = String::new();
        guides.append_catalog(&mut catalog);
        for name in ["private", "hidden"] {
            assert!(!catalog.contains(name));
            assert!(!dir.join(format!("{name}.md")).exists());
        }
        Ok(())
    }

    #[test]
    fn personal_overrides_shadow_shared_skills_without_enabling_manual_skills() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let shared = home.path().join(".agents/skills");
        let personal = home.path().join(".gemini/config/skills");
        for name in ["draft", "manual"] {
            for root in [&shared, &personal] {
                fs::create_dir_all(root.join(name))?;
            }
            fs::write(
                shared.join(name).join("SKILL.md"),
                "---\ndescription: Shared instructions\n---\nDo not load.",
            )?;
        }
        fs::write(
            personal.join("manual/SKILL.md"),
            "---\ndescription: Manual\ndisable-model-invocation: true\n---\nManual only.",
        )?;
        fs::write(
            personal.join("draft/SKILL.md"),
            "---\ndescription: Draft a reply\ndisable-slash-command: true\nallowed-tools: Bash\n---\nKeep it short.",
        )?;
        fs::write(personal.join("draft/script"), "not part of the guide")?;
        let source = home.path().join("dotfiles/brief");
        fs::create_dir_all(&source)?;
        fs::write(
            source.join("SKILL.md"),
            "---\ndescription: Shorten a reply\n---\nSummarize.",
        )?;
        symlink(&source, shared.join("brief"))?;
        let guides = prepare(
            home.path(),
            work.path(),
            PREPARATION_LIMIT,
            &CancelToken::never(),
        )
        .unwrap();
        let dir = guides.directory.path();
        assert_eq!(fs::read_to_string(dir.join("draft.md"))?, "Keep it short.");
        assert_eq!(fs::read_to_string(dir.join("brief.md"))?, "Summarize.");
        assert_eq!(fs::read_dir(dir)?.count(), 2);
        let mut catalog = String::new();
        guides.append_catalog(&mut catalog);
        assert!(catalog.contains("Draft a reply"));
        assert!(!catalog.contains("manual") && !catalog.contains("Keep it short."));
        Ok(())
    }

    #[test]
    fn an_incomplete_scan_exposes_no_guides() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let first = home.path().join(".gemini/config/skills/brief");
        fs::create_dir_all(&first)?;
        fs::write(
            first.join("SKILL.md"),
            "---\ndescription: Brief\n---\nShort.",
        )?;
        fs::create_dir(home.path().join(".agents"))?;
        fs::write(home.path().join(".agents/skills"), "not a directory")?;
        let scan = |timeout| prepare(home.path(), work.path(), timeout, &CancelToken::never());
        assert!(scan(Duration::ZERO).is_none());
        assert!(scan(PREPARATION_LIMIT).is_none());
        assert!(fs::read_dir(work.path())?.next().is_none());
        Ok(())
    }
}
