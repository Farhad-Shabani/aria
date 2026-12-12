use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Device, Job, ModelIdentity, READOUT_SCHEMA, Schema};
use aria_kit::primitives::private_fs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readout {
    pub header: ReadoutHeader,
    pub lines: Vec<ReadoutLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadoutHeader {
    pub build: Build,
    pub model: ModelIdentity,
    pub device: Device,
    pub language: String,
    pub writing: Option<Writing>,
    /// Whole recordings have no replay stride.
    pub stride_ms: Option<u32>,
    /// Includes all work before the first entry.
    pub load_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub label: Option<String>,
    pub commit: Option<String>,
    pub dirty: Option<bool>,
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Writing {
    Commands,
    Prose,
}

impl Writing {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Commands => "commands",
            Self::Prose => "prose",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadoutLine {
    pub id: String,
    /// Everything finalized or delivered for the entry, even when it later
    /// failed.
    pub text: String,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Heard,
    NoSpeech,
    Failed(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ReadoutError {
    #[error("readout {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("readout schema {found} is not the schema {READOUT_SCHEMA} this build reads")]
    Unsupported { found: u32 },
    #[error("readout {path} line {line} is malformed: {source}")]
    Malformed {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("readout {path} line {line} is cut off")]
    Torn { path: PathBuf, line: usize },
    #[error("readout {path} does not answer its job: {reason}")]
    Mismatch { path: PathBuf, reason: String },
    #[error("readout {path} could not take a line: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// Reserve the output before loading the model so path errors fail early.
pub struct ReadoutFile {
    path: PathBuf,
    part: PathBuf,
    file: Option<File>,
}

impl ReadoutFile {
    pub fn create(path: &Path) -> Result<Self, ReadoutError> {
        let part = part_path(path);
        let exists = path.try_exists().map_err(|source| ReadoutError::Io {
            path: path.to_owned(),
            source,
        })?;
        if exists {
            return Err(ReadoutError::Io {
                path: path.to_owned(),
                source: io::Error::from(io::ErrorKind::AlreadyExists),
            });
        }
        let file = private_fs::create_file(&part).map_err(|source| ReadoutError::Io {
            path: part.clone(),
            source,
        })?;
        Ok(Self {
            path: path.to_owned(),
            part,
            file: Some(file),
        })
    }

    pub fn start(mut self, header: &ReadoutHeader) -> Result<ReadoutWriter, ReadoutError> {
        #[derive(Serialize)]
        struct Stamped<'a> {
            schema: u32,
            #[serde(flatten)]
            header: &'a ReadoutHeader,
        }

        let Some(file) = self.file.take() else {
            unreachable!("only `start` takes the file, and it consumes the value");
        };
        let mut writer = ReadoutWriter {
            path: std::mem::take(&mut self.path),
            part: std::mem::take(&mut self.part),
            file: BufWriter::new(file),
        };
        writer.push_value(&Stamped {
            schema: READOUT_SCHEMA,
            header,
        })?;
        Ok(writer)
    }
}

impl Drop for ReadoutFile {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// Flush each entry so a crash preserves completed work.
pub struct ReadoutWriter {
    path: PathBuf,
    part: PathBuf,
    file: BufWriter<File>,
}

impl ReadoutWriter {
    pub fn push(&mut self, line: &ReadoutLine) -> Result<(), ReadoutError> {
        self.push_value(line)
    }

    /// A hard link prevents overwriting a competing readout.
    pub fn finish(mut self) -> Result<(), ReadoutError> {
        let io = |source| ReadoutError::Io {
            path: self.path.clone(),
            source,
        };
        self.file.flush().map_err(io)?;
        self.file.get_ref().sync_all().map_err(io)?;
        std::fs::hard_link(&self.part, &self.path).map_err(io)?;
        std::fs::remove_file(&self.part).map_err(io)
    }

    fn push_value(&mut self, value: &impl Serialize) -> Result<(), ReadoutError> {
        let mut bytes = serde_json::to_vec(value).map_err(|source| ReadoutError::Encode {
            path: self.path.clone(),
            source,
        })?;
        bytes.push(b'\n');
        self.file
            .write_all(&bytes)
            .and_then(|()| self.file.flush())
            .map_err(|source| ReadoutError::Io {
                path: self.part.clone(),
                source,
            })
    }
}

fn part_path(path: &Path) -> PathBuf {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    PathBuf::from(part)
}

pub fn read_readout_for<'a>(
    path: &Path,
    ids: impl IntoIterator<Item = &'a str>,
) -> Result<Readout, ReadoutError> {
    read_lines(path, ids, Coverage::Complete)?.ok_or_else(|| ReadoutError::Mismatch {
        path: path.to_owned(),
        reason: "it has no header".to_owned(),
    })
}

pub fn read_partial_for(job: &Job) -> Result<Option<Readout>, ReadoutError> {
    read_lines(&part_path(job.readout()), job.ids(), Coverage::Prefix)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Coverage {
    Complete,
    Prefix,
}

fn read_lines<'a>(
    path: &Path,
    ids: impl IntoIterator<Item = &'a str>,
    coverage: Coverage,
) -> Result<Option<Readout>, ReadoutError> {
    let io = |source| ReadoutError::Io {
        path: path.to_owned(),
        source,
    };
    let mismatch = |reason| ReadoutError::Mismatch {
        path: path.to_owned(),
        reason,
    };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if coverage == Coverage::Prefix && error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(io(error)),
    };
    let mut reader = BufReader::new(file);
    let mut ids = ids.into_iter();
    let mut header = None;
    let mut lines = Vec::new();
    // A crash can split a UTF-8 character.
    let mut buffer = Vec::new();
    for number in 1.. {
        buffer.clear();
        if reader.read_until(b'\n', &mut buffer).map_err(io)? == 0 {
            break;
        }
        let Some(line) = buffer.strip_suffix(b"\n") else {
            if coverage == Coverage::Prefix {
                break;
            }
            return Err(ReadoutError::Torn {
                path: path.to_owned(),
                line: number,
            });
        };
        let malformed = |source| ReadoutError::Malformed {
            path: path.to_owned(),
            line: number,
            source,
        };
        if number == 1 {
            header = Some(read_header(line, malformed)?);
        } else {
            let row: ReadoutLine = serde_json::from_slice(line).map_err(malformed)?;
            let id = ids
                .next()
                .ok_or_else(|| mismatch(format!("unexpected entry {}", row.id)))?;
            if row.id != id {
                return Err(mismatch(format!("{} where {id} was due", row.id)));
            }
            lines.push(row);
        }
    }
    let Some(header) = header else {
        return Ok(None);
    };
    if coverage == Coverage::Complete
        && let Some(id) = ids.next()
    {
        return Err(mismatch(format!("missing entry {id}")));
    }
    Ok(Some(Readout { header, lines }))
}

fn read_header(
    line: &[u8],
    malformed: impl Fn(serde_json::Error) -> ReadoutError,
) -> Result<ReadoutHeader, ReadoutError> {
    let mut value: serde_json::Value = serde_json::from_slice(line).map_err(&malformed)?;
    let Schema { schema } = Schema::deserialize(&value).map_err(&malformed)?;
    if schema != READOUT_SCHEMA {
        return Err(ReadoutError::Unsupported { found: schema });
    }
    if let Some(fields) = value.as_object_mut() {
        fields.remove("schema");
    }
    ReadoutHeader::deserialize(value).map_err(malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readout() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("readout.jsonl");
        (directory, path)
    }

    fn job(path: &Path) -> Job {
        Job::new(
            crate::Depth::Model,
            crate::Engine {
                backend: "whisper".to_owned(),
                model: None,
                device: None,
                language: None,
                python: None,
            },
            vec![path.with_file_name("a.wav"), path.with_file_name("b.wav")],
            path.to_owned(),
        )
        .unwrap()
    }

    fn header() -> ReadoutHeader {
        ReadoutHeader {
            build: Build {
                label: Some("HEAD".to_owned()),
                commit: Some("ba1c0816".to_owned()),
                dirty: Some(false),
                version: "0.13.0".to_owned(),
            },
            model: ModelIdentity {
                path: PathBuf::from("/models/whisper"),
                files: Vec::new(),
            },
            device: Device::Cpu,
            language: "en".to_owned(),
            writing: None,
            stride_ms: None,
            load_ms: 1200,
        }
    }

    fn line(id: &str, outcome: Outcome) -> ReadoutLine {
        ReadoutLine {
            id: id.to_owned(),
            text: format!("text of {id}"),
            outcome,
        }
    }

    fn started(path: &Path, header: &ReadoutHeader) -> ReadoutWriter {
        ReadoutFile::create(path).unwrap().start(header).unwrap()
    }

    #[test]
    fn a_finished_readout_reads_back_in_entry_order() {
        let (_directory, path) = readout();
        let mut writer = started(&path, &header());
        writer.push(&line("a", Outcome::Heard)).unwrap();
        writer
            .push(&line("b", Outcome::Failed("decode".to_owned())))
            .unwrap();

        writer.finish().unwrap();

        let readout = read_readout_for(&path, ["a", "b"]).unwrap();
        assert_eq!(readout.header, header());
        assert_eq!(
            readout.lines[1].outcome,
            Outcome::Failed("decode".to_owned())
        );
        assert!(!part_path(&path).exists());
    }

    #[test]
    fn an_unfinished_readout_keeps_only_its_part_file() {
        let (_directory, path) = readout();
        let mut writer = started(&path, &header());
        writer.push(&line("a", Outcome::NoSpeech)).unwrap();

        drop(writer);

        assert!(!path.exists());
        let partial = read_partial_for(&job(&path)).unwrap().unwrap();
        assert_eq!(partial.lines, [line("a", Outcome::NoSpeech)]);
    }

    #[test]
    fn an_unstarted_readout_leaves_no_part_file() {
        let (_directory, path) = readout();

        let reserved = ReadoutFile::create(&path).unwrap();
        assert!(read_partial_for(&job(&path)).unwrap().is_none());
        drop(reserved);
        assert!(!part_path(&path).exists());
        assert!(read_partial_for(&job(&path)).unwrap().is_none());
    }

    #[test]
    fn a_readout_that_appears_meanwhile_is_not_replaced() {
        let (_directory, path) = readout();
        let mut writer = started(&path, &header());
        writer.push(&line("a", Outcome::Heard)).unwrap();
        std::fs::write(&path, "someone else's").unwrap();

        assert!(writer.finish().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "someone else's");
    }

    #[test]
    fn a_line_cut_off_inside_a_character_is_left_out_of_a_partial_readout() {
        let (_directory, path) = readout();
        let mut writer = started(&path, &header());
        writer.push(&line("a", Outcome::Heard)).unwrap();
        writer.finish().unwrap();
        let part = part_path(&path);
        let mut bytes = std::fs::read(&path).unwrap();
        // Cut between the two bytes of "é".
        bytes.extend_from_slice(b"{\"id\":\"b\",\"text\":\"caf\xc3");
        std::fs::write(&part, bytes).unwrap();

        let partial = read_partial_for(&job(&path)).unwrap().unwrap();

        assert_eq!(partial.lines, [line("a", Outcome::Heard)]);
    }

    #[test]
    fn a_partial_readout_must_be_an_ordered_prefix_of_its_job() {
        let (_directory, path) = readout();
        let job = job(&path);
        let mut writer = started(&path, &header());
        for id in job.ids() {
            writer.push(&line(id, Outcome::Heard)).unwrap();
        }
        assert_eq!(read_partial_for(&job).unwrap().unwrap().lines.len(), 2);
        writer.push(&line("extra", Outcome::Heard)).unwrap();
        assert!(matches!(
            read_partial_for(&job),
            Err(ReadoutError::Mismatch { .. })
        ));
    }

    #[test]
    fn a_readout_must_answer_each_entry_once() {
        for ids in [&["a"][..], &["a", "a"]] {
            let (_directory, path) = readout();
            let mut writer = started(&path, &header());
            for id in ids {
                writer.push(&line(id, Outcome::Heard)).unwrap();
            }
            writer.finish().unwrap();

            assert!(
                matches!(
                    read_readout_for(&path, ["a", "b"]),
                    Err(ReadoutError::Mismatch { .. })
                ),
                "{ids:?}"
            );
        }
    }

    #[test]
    fn a_readout_of_another_format_is_unsupported() {
        let (_directory, path) = readout();
        let other = crate::READOUT_SCHEMA + 1;
        std::fs::write(&path, format!("{{\"schema\":{other}}}\n")).unwrap();

        assert!(matches!(
            read_readout_for(&path, ["a"]),
            Err(ReadoutError::Unsupported { found }) if found == other
        ));
    }

    #[test]
    fn a_complete_readout_refuses_a_torn_line_and_a_missing_header() {
        let (directory, path) = readout();
        let mut writer = started(&path, &header());
        writer.push(&line("a", Outcome::Heard)).unwrap();
        writer.push(&line("b", Outcome::Heard)).unwrap();
        writer.finish().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.pop();
        let torn = directory.path().join("torn.jsonl");
        std::fs::write(&torn, bytes).unwrap();
        let headless = directory.path().join("headless.jsonl");
        std::fs::write(&headless, "").unwrap();

        assert!(matches!(
            read_readout_for(&torn, ["a", "b"]),
            Err(ReadoutError::Torn { line: 3, .. })
        ));
        assert!(matches!(
            read_readout_for(&headless, []),
            Err(ReadoutError::Mismatch { .. })
        ));
    }
}
