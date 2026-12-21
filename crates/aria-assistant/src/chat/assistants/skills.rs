use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_platform::volume::{self, Mounts};
use aria_primitives::private_fs;
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use tempfile::TempDir;

use crate::chat::AssistantError;

const MAX_ENTRIES: usize = 256;
pub(super) const MAX_SKILL_BYTES: u64 = 64 * 1024;
pub(super) const MAX_SETTINGS_BYTES: u64 = 512 * 1024;
pub(super) const PREPARATION_LIMIT: Duration = Duration::from_secs(1);

pub(super) fn catalog<T>(
    cancel: &CancelToken,
    collect: impl FnOnce(&mut Scan<'_>, &mut Vec<T>) -> io::Result<()>,
) -> Result<Vec<T>, AssistantError> {
    let mut names = Vec::new();
    let result = Scan::new(None, PREPARATION_LIMIT, cancel)
        .and_then(|mut scan| scan.collect(|scan| collect(scan, &mut names)));
    if cancel.is_cancelled() {
        return Err(AssistantError::Cancelled);
    }
    match result {
        Ok(()) => Ok(names),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            Err(AssistantError::Timeout(PREPARATION_LIMIT))
        }
        Err(error) => {
            tracing::warn!(kind = ?error.kind(), "could not list personal skills");
            Err(AssistantError::Failed(
                "the skill list could not be read".to_owned(),
            ))
        }
    }
}

pub(super) fn prepare<T>(
    provider: &str,
    selected: Option<&str>,
    timeout: Duration,
    cancel: &CancelToken,
    collect: impl FnOnce(&mut Scan<'_>) -> io::Result<Option<T>>,
) -> Result<Option<T>, AssistantError> {
    let result = Scan::new(selected, timeout, cancel).and_then(|mut scan| scan.collect(collect));
    if cancel.is_cancelled() {
        return Err(AssistantError::Cancelled);
    }
    match result {
        Ok(None) if selected.is_some() => Err(AssistantError::SkillUnavailable),
        Ok(snapshot) => Ok(snapshot),
        Err(error) if selected.is_none() => {
            tracing::warn!(provider, kind = ?error.kind(), "skipping personal skills");
            Ok(None)
        }
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            Err(AssistantError::Timeout(timeout.min(PREPARATION_LIMIT)))
        }
        Err(error) => Err(AssistantError::SkillPreparation(error)),
    }
}

pub(super) fn staging_dir(parent: &Path, prefix: &str) -> io::Result<TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

pub(super) fn write_file(path: &Path, text: &str) -> io::Result<()> {
    private_fs::create_file(path)?.write_all(text.as_bytes())
}

pub(super) struct Scan<'a> {
    mounts: Mounts,
    pub(super) selected: Option<&'a str>,
    deadline: Instant,
    cancel: &'a CancelToken,
    remaining: usize,
}

impl<'a> Scan<'a> {
    fn new(
        selected: Option<&'a str>,
        timeout: Duration,
        cancel: &'a CancelToken,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + timeout.min(PREPARATION_LIMIT);
        Ok(Self {
            mounts: Mounts::load().map_err(io::Error::other)?,
            selected,
            deadline,
            cancel,
            remaining: MAX_ENTRIES,
        })
    }

    fn check(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() || Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    fn collect<T>(&mut self, collect: impl FnOnce(&mut Self) -> io::Result<T>) -> io::Result<T> {
        self.check()?;
        let result = collect(self);
        self.check()?;
        result
    }

    // Even checking existence on a stalled network volume can outlive the turn.
    pub(super) fn local(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        self.check()?;
        match self.mounts.canonicalize(path) {
            Ok(path) => Ok(Some(path)),
            Err(volume::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(volume::Error::Io(e)) => Err(e),
            Err(volume::Error::Network) => Err(io::ErrorKind::PermissionDenied.into()),
        }
    }

    pub(super) fn settings<T: serde::de::DeserializeOwned + Default>(
        &self,
        path: &Path,
    ) -> io::Result<T> {
        let Some(path) = self.local(path)? else {
            return Ok(T::default());
        };
        let text = read_file(&path, MAX_SETTINGS_BYTES)?;
        serde_json::from_str(&text).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    pub(super) fn visit(
        &mut self,
        root: &Path,
        mut visit: impl FnMut(&str, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let Some(root) = self.local(root)? else {
            return Ok(());
        };
        if !trusted_directory(&root) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for entry in fs::read_dir(root)? {
            self.check()?;
            self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or(io::ErrorKind::InvalidData)?;
            let entry = entry?;
            let filename = entry.file_name();
            let Some(name) = filename.to_str().filter(|name| valid_name(name)) else {
                continue;
            };
            // Dotfile managers link skill folders. Never follow a link at SKILL.md.
            let directory = match self.local(&entry.path()) {
                Ok(Some(directory)) => directory,
                Err(error) if self.selected == Some(name) => return Err(error),
                _ => continue,
            };
            let file = directory.join("SKILL.md");
            if trusted_directory(&directory) && !self.mounts.is_mount_point(&file) {
                visit(name, &file)?;
            }
        }
        self.check()
    }
}

pub(super) fn trusted_directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir() && trusted(&metadata))
}

fn trusted(metadata: &fs::Metadata) -> bool {
    metadata.uid() == rustix::process::getuid().as_raw() && metadata.mode() & 0o022 == 0
}

pub(super) fn read_file(path: &Path, limit: u64) -> io::Result<String> {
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

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) struct Header {
    pub name: Option<String>,
    pub description: Option<String>,
    pub argument_hint: Option<ArgumentHint>,
    #[serde(default)]
    pub disable_model_invocation: bool,
    pub user_invocable: Option<bool>,
    pub disable_slash_command: Option<bool>,
    #[serde(rename = "allowed-tools")]
    _discarded: Option<serde::de::IgnoredAny>,
    #[serde(rename = "license")]
    _license: Option<serde::de::IgnoredAny>,
    #[serde(rename = "compatibility")]
    _compatibility: Option<serde::de::IgnoredAny>,
    #[serde(rename = "metadata")]
    _metadata: Option<serde::de::IgnoredAny>,
}

// An unquoted hint such as [topic] is a list in YAML.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum ArgumentHint {
    Text(String),
    List(Vec<String>),
}

pub(super) fn parse<'a>(name: &str, text: &'a str) -> Option<(Header, &'a str)> {
    let text = text.trim_start_matches('\u{feff}');
    if text.contains("!`") || text.contains("```!") {
        return None;
    }
    let (header, body) = split_header(text)?;
    if header
        .name
        .as_deref()
        .is_some_and(|declared| declared != name)
        || body.trim().is_empty()
    {
        return None;
    }
    Some((header, body))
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_catalog_that_runs_out_of_time_does_not_return_partial_results() {
        let result = catalog(&CancelToken::never(), |scan, names| {
            names.push("draft".to_owned());
            scan.deadline = Instant::now();
            Ok(())
        });
        assert!(matches!(result, Err(AssistantError::Timeout(_))));
    }

    #[test]
    fn a_network_skill_does_not_block_a_local_neighbor() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let remote = home.join("share");
        let skills = home.join("skills");
        fs::create_dir_all(remote.join("draft"))?;
        fs::create_dir_all(skills.join("brief"))?;
        symlink(remote.join("draft"), skills.join("draft"))?;
        symlink(remote.join("settings.json"), home.join("settings.json"))?;
        let cancel = CancelToken::never();
        let mut scan = Scan::new(None, PREPARATION_LIMIT, &cancel)?;
        scan.mounts = Mounts::from_network([remote.clone()]);
        let mut names = Vec::new();
        scan.visit(&skills, |name, _| {
            names.push(name.to_owned());
            Ok(())
        })?;
        assert_eq!(names, ["brief"]);
        assert!(scan.local(&home.join("settings.json")).is_err());
        assert!(scan.visit(&remote, |_, _| Ok(())).is_err());
        Ok(())
    }
}
