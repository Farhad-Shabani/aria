//! The lines a field job's driver and bench trade to keep the bench's field
//! in step with each trial. They share the driver's stdout with its progress
//! lines, so each opens with the `barrier` frame. A latency job's progress
//! lines are trial numbers, which never do. `BARRIER_VERSION` versions the
//! frame and every line.

use std::fmt;
use std::str::FromStr;

use sha2::{Digest, Sha256};

const FRAME: &str = "barrier ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarrierLine {
    /// Driver: the barrier version it speaks, before any other line.
    Version { version: u32 },
    /// Driver: the trial is next, so the bench resets its field.
    Ready { trial: u64 },
    /// Bench: run the trial, delivering only into process `pid`, the bench's
    /// target.
    Go { trial: u64, pid: u32 },
    /// Driver: the trial posted text with this digest.
    Posted { trial: u64, digest: PostedDigest },
    /// Bench: the field held the posted text, and its edits are kept.
    Sealed { trial: u64 },
}

/// Identifies posted text without the text crossing the barrier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostedDigest {
    sha256: [u8; 32],
    utf16_units: u64,
}

impl PostedDigest {
    pub fn from_text(text: &str) -> Self {
        Self {
            sha256: Sha256::digest(text.as_bytes()).into(),
            utf16_units: text.encode_utf16().count() as u64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is no barrier line")]
pub struct UnknownBarrierLine(pub String);

impl BarrierLine {
    /// Whether `line` carries the barrier frame, well formed or not. Every
    /// other line on a field job's stdout is progress.
    pub fn is_framed(line: &str) -> bool {
        line.starts_with(FRAME)
    }
}

impl fmt::Display for BarrierLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(FRAME)?;
        match self {
            Self::Version { version } => write!(f, "version {version}"),
            Self::Ready { trial } => write!(f, "ready {trial}"),
            Self::Go { trial, pid } => write!(f, "go {trial} {pid}"),
            Self::Posted { trial, digest } => {
                write!(f, "posted {trial} ")?;
                for byte in digest.sha256 {
                    write!(f, "{byte:02x}")?;
                }
                write!(f, " {}", digest.utf16_units)
            }
            Self::Sealed { trial } => write!(f, "sealed {trial}"),
        }
    }
}

impl FromStr for BarrierLine {
    type Err = UnknownBarrierLine;

    fn from_str(line: &str) -> Result<Self, UnknownBarrierLine> {
        let unknown = || UnknownBarrierLine(line.to_owned());
        let words: Vec<&str> = line
            .strip_prefix(FRAME)
            .ok_or_else(unknown)?
            .split(' ')
            .collect();
        let parsed = match words[..] {
            ["version", version] => Self::Version {
                version: number(version).ok_or_else(unknown)?,
            },
            ["ready", trial] => Self::Ready {
                trial: number(trial).ok_or_else(unknown)?,
            },
            ["go", trial, pid] => Self::Go {
                trial: number(trial).ok_or_else(unknown)?,
                pid: number(pid).ok_or_else(unknown)?,
            },
            ["posted", trial, sha256, units] => Self::Posted {
                trial: number(trial).ok_or_else(unknown)?,
                digest: PostedDigest {
                    sha256: hex(sha256).ok_or_else(unknown)?,
                    utf16_units: number(units).ok_or_else(unknown)?,
                },
            },
            ["sealed", trial] => Self::Sealed {
                trial: number(trial).ok_or_else(unknown)?,
            },
            _ => return Err(unknown()),
        };
        // Numbers parse from forms such as `+3`, `03` and `0A` that the
        // other end never writes.
        if parsed.to_string() != line {
            return Err(unknown());
        }
        Ok(parsed)
    }
}

fn number<T: FromStr>(word: &str) -> Option<T> {
    word.parse().ok()
}

fn hex(word: &str) -> Option<[u8; 32]> {
    let mut bytes = [0; 32];
    if word.len() != 2 * bytes.len() || !word.is_ascii() {
        return None;
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&word[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn every_barrier_line_reads_back_from_its_text() {
        for (line, text) in [
            (
                BarrierLine::Version { version: 2 },
                "barrier version 2".to_owned(),
            ),
            (
                BarrierLine::Ready { trial: 3 },
                "barrier ready 3".to_owned(),
            ),
            (
                BarrierLine::Go {
                    trial: u64::MAX,
                    pid: u32::MAX,
                },
                format!("barrier go {} {}", u64::MAX, u32::MAX),
            ),
            (
                BarrierLine::Posted {
                    trial: 3,
                    digest: PostedDigest::from_text("abc"),
                },
                format!("barrier posted 3 {ABC_SHA256} 3"),
            ),
            (
                BarrierLine::Sealed { trial: 0 },
                "barrier sealed 0".to_owned(),
            ),
        ] {
            assert!(BarrierLine::is_framed(&text));
            assert_eq!(line.to_string(), text);
            assert_eq!(text.parse(), Ok(line));
        }
    }

    #[test]
    fn a_digest_counts_utf16_units_and_tells_texts_apart() {
        let posted = |text| BarrierLine::Posted {
            trial: 1,
            digest: PostedDigest::from_text(text),
        };

        assert!(posted("hé🙂").to_string().ends_with(" 4"));
        assert_eq!(
            PostedDigest::from_text("hé🙂"),
            PostedDigest::from_text("hé🙂")
        );
        assert_ne!(
            PostedDigest::from_text("hé🙂"),
            PostedDigest::from_text("he🙂")
        );
    }

    #[test]
    fn a_line_off_the_grammar_is_unknown() {
        let upper = ABC_SHA256.to_uppercase();
        for line in [
            "ready 3".to_owned(),
            "barrier".to_owned(),
            "barrier  ready 3".to_owned(),
            "barrier go 3".to_owned(),
            "barrier go +3 7".to_owned(),
            "barrier go 3 4294967296".to_owned(),
            "barrier ready 03".to_owned(),
            "barrier ready -1".to_owned(),
            "barrier ready 3 ".to_owned(),
            "barrier sealed".to_owned(),
            "barrier version".to_owned(),
            "barrier posted 3 abc 3".to_owned(),
            format!("barrier posted 3 {upper} 3"),
            format!("barrier posted 3 {} 3", "é".repeat(32)),
            "barrier stop 3".to_owned(),
        ] {
            assert_eq!(
                line.parse::<BarrierLine>(),
                Err(UnknownBarrierLine(line.clone()))
            );
        }
    }
}
