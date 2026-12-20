use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

const MAX_ENTRIES: usize = 256;
pub(super) const MAX_SKILL_BYTES: u64 = 64 * 1024;
pub(super) const PREPARATION_LIMIT: Duration = Duration::from_secs(1);

pub(super) fn scan(
    roots: impl IntoIterator<Item = PathBuf>,
    deadline: Instant,
    cancel: &CancelToken,
    mut visit: impl FnMut(&str, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let check = || {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok::<_, io::Error>(())
    };
    let mut remaining = MAX_ENTRIES;
    for root in roots {
        check()?;
        if !root.try_exists()? {
            continue;
        }
        let root = trusted_directory(&root)?;
        let synced = root.join("synced");
        for entry in fs::read_dir(root)? {
            check()?;
            remaining = remaining.checked_sub(1).ok_or(io::ErrorKind::InvalidData)?;
            let entry = entry?;
            let filename = entry.file_name();
            let Some(name) = filename.to_str().filter(|name| valid_name(name)) else {
                continue;
            };
            // Dotfile managers link skill folders. Never follow a link at SKILL.md.
            let Ok(directory) = trusted_directory(&entry.path()) else {
                continue;
            };
            if !directory.starts_with(&synced) {
                visit(name, &directory.join("SKILL.md"))?;
            }
        }
    }
    check()
}

pub(super) fn trusted_directory(path: &Path) -> io::Result<PathBuf> {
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
        && name != "synced"
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) struct Header {
    name: Option<String>,
    pub description: Option<String>,
    pub argument_hint: Option<ArgumentHint>,
    #[serde(default)]
    pub disable_model_invocation: bool,
    pub user_invocable: Option<bool>,
    pub disable_slash_command: Option<bool>,
    #[serde(rename = "allowed-tools")]
    _discarded: Option<serde::de::IgnoredAny>,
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
