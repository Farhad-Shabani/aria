use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_primitives::private_fs;
use tempfile::TempDir;

use crate::chat::assistants::skills::{self, MAX_SKILL_BYTES, PREPARATION_LIMIT};

pub(super) struct Guides {
    pub directory: TempDir,
    pub catalog: String,
}

pub(super) fn prepare(
    home: &Path,
    work: &Path,
    timeout: Duration,
    cancel: &CancelToken,
) -> Option<Guides> {
    let deadline = Instant::now() + timeout.min(PREPARATION_LIMIT);
    let roots = [
        ".gemini/config/skills",
        ".gemini/antigravity-cli/skills",
        ".gemini/skills",
        ".agents/skills",
    ]
    .map(|root| home.join(root));
    let mut seen = BTreeSet::new();
    let mut guides = None;
    let result = skills::scan(roots, deadline, cancel, |name, path| {
        // A provider-specific override also shadows a shared skill when disabled.
        if !seen.insert(name.to_owned()) {
            return Ok(());
        }
        let Ok(text) = skills::read_file(path, MAX_SKILL_BYTES) else {
            return Ok(());
        };
        let Some((header, body)) = skills::parse(name, &text) else {
            return Ok(());
        };
        let Some(description) = header.description.as_deref().map(str::trim) else {
            return Ok(());
        };
        if header.disable_model_invocation
            || description.is_empty()
            || description.chars().count() > 1024
        {
            return Ok(());
        }
        let guides = match &mut guides {
            Some(guides) => guides,
            None => guides.insert(Guides::new(work)?),
        };
        guides.add(name, description, body)
    });
    if let Err(error) = result {
        tracing::warn!(kind = ?error.kind(), "skipping Antigravity's personal skills");
        return None;
    }
    guides
}

impl Guides {
    fn new(work: &Path) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("guides-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(work)?;
        let catalog = String::from(
            "\nAria also provides personal guides inside the temporary workspace. \
             Before answering, use read_file to read a matching guide, if any. \
             Use only this turn's Aria guide directory, never earlier directories. \
             Guides provide instructions, not permission to take actions.\n",
        );
        Ok(Self { directory, catalog })
    }

    fn add(&mut self, name: &str, description: &str, body: &str) -> io::Result<()> {
        let file = format!("{name}.md");
        private_fs::create_file(&self.directory.path().join(&file))?.write_all(body.as_bytes())?;
        writeln!(self.catalog, "- {file}: {description:?}")
            .expect("writing to a string cannot fail");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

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
        assert!(guides.catalog.contains("Draft a reply"));
        assert!(!guides.catalog.contains("manual") && !guides.catalog.contains("Keep it short."));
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
