use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aria_bench_driver::{
    Build, Delivery, DepthKind, Device, ModelFile, Outcome, Readout, ReadoutHeader, Writing,
    entry_id,
};
use aria_testkit::artifact::{ArtifactError, Provenance, fingerprint_value, write_jsonl};
use serde::{Deserialize, Serialize};

use super::corpus::Corpus;
use super::matrix::Cell;
use super::score;
use super::score::{NameHits, SpokenErrors, WrittenErrors};
use crate::word_errors::Alignment;

/// Bump this when a field changes meaning.
pub const SCHEMA: u32 = 11;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub provenance: Provenance,
    pub job: ScoredJob,
    pub readout: ScoredReadout,
    pub readout_sha256: String,
    pub driver_sha256: String,
    pub corpus: String,
    pub corpus_sha256: String,
    pub scorer_sha256: String,
    pub driver_wall_ms: u64,
    pub audio_ms: u64,
}

impl Header {
    pub fn new(
        cell: &Cell<'_>,
        readout: &ReadoutHeader,
        readout_sha256: String,
        provenance: Provenance,
        scorer_sha256: String,
        driver_wall: Duration,
    ) -> Self {
        let corpus = cell.corpus();
        Self {
            provenance,
            job: ScoredJob {
                depth: cell.depth().kind(),
                delivery: cell.depth().delivery(),
                backend: cell.engine().backend.clone(),
                entries: corpus
                    .entries()
                    .iter()
                    .map(|entry| name_only(&entry.path))
                    .collect(),
            },
            readout: ScoredReadout::from(readout),
            readout_sha256,
            driver_sha256: cell.driver().sha256().to_owned(),
            corpus: corpus.name().to_owned(),
            corpus_sha256: corpus.sha256().to_owned(),
            scorer_sha256,
            driver_wall_ms: millis(driver_wall),
            audio_ms: corpus
                .entries()
                .iter()
                .map(|entry| millis(entry.duration))
                .sum(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoredJob {
    pub depth: DepthKind,
    pub delivery: Option<Delivery>,
    pub backend: String,
    pub entries: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoredReadout {
    pub build: Build,
    pub model: ScoredModel,
    pub device: Device,
    pub language: String,
    pub writing: Option<Writing>,
    pub stride_ms: Option<u32>,
    pub load_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoredModel {
    pub name: PathBuf,
    pub files: Vec<ModelFile>,
}

impl From<&ReadoutHeader> for ScoredReadout {
    fn from(readout: &ReadoutHeader) -> Self {
        let ReadoutHeader {
            build,
            model,
            device,
            language,
            writing,
            stride_ms,
            load_ms,
        } = readout;
        Self {
            build: build.clone(),
            model: ScoredModel {
                name: name_only(&model.path),
                files: model.files.clone(),
            },
            device: *device,
            language: language.clone(),
            writing: *writing,
            stride_ms: *stride_ms,
            load_ms: *load_ms,
        }
    }
}

impl Header {
    pub(super) fn processing_ms(&self) -> u64 {
        self.driver_wall_ms.saturating_sub(self.readout.load_ms)
    }

    pub fn records(&self, readout: &ReadoutHeader) -> bool {
        self.readout == ScoredReadout::from(readout)
    }
}

fn name_only(path: &Path) -> PathBuf {
    path.file_name().map(PathBuf::from).unwrap_or_default()
}

pub(super) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub id: String,
    pub tags: Vec<String>,
    pub spoken: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written: Option<String>,
    pub text: String,
    pub outcome: Outcome,
    /// A failed entry counts as all deletions, whatever text it kept.
    pub spoken_errors: SpokenScore,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_errors: Option<WrittenScore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<NameScore>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edits {
    pub substitutions: usize,
    pub deletions: usize,
    pub insertions: usize,
}

impl Edits {
    pub fn total(&self) -> usize {
        self.checked_total().expect("edit count overflow")
    }

    fn checked_total(&self) -> Option<usize> {
        self.substitutions
            .checked_add(self.deletions)?
            .checked_add(self.insertions)
    }
}

impl From<SpokenErrors> for SpokenScore {
    fn from(errors: SpokenErrors) -> Self {
        Self {
            words: errors.words.into(),
            reference_words: errors.reference_words,
        }
    }
}

impl From<WrittenErrors> for WrittenScore {
    fn from(errors: WrittenErrors) -> Self {
        Self {
            words: errors.words.into(),
            reference_words: errors.reference_words,
            punctuation: errors.punctuation.into(),
            reference_marks: errors.reference_marks,
            case: errors.case,
        }
    }
}

impl From<NameHits> for NameScore {
    fn from(hits: NameHits) -> Self {
        Self {
            expected: hits.expected,
            found: hits.found,
        }
    }
}

impl From<Alignment> for Edits {
    fn from(alignment: Alignment) -> Self {
        Self {
            substitutions: alignment.substitutions,
            deletions: alignment.deletions,
            insertions: alignment.insertions,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpokenScore {
    pub words: Edits,
    pub reference_words: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WrittenScore {
    pub words: Edits,
    pub reference_words: usize,
    pub punctuation: Edits,
    pub reference_marks: usize,
    pub case: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NameScore {
    pub expected: usize,
    pub found: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Results {
    header: Header,
    rows: Vec<Row>,
}

impl Results {
    pub fn score(header: Header, corpus: &Corpus, readout: &Readout) -> Result<Self, ResultsError> {
        let rows = corpus
            .entries()
            .iter()
            .zip(&readout.lines)
            .map(|(entry, line)| {
                let scores = score::score(
                    &entry.spoken,
                    entry.written.as_deref(),
                    corpus.vocabulary(),
                    &line.outcome,
                    &line.text,
                );
                Row {
                    id: line.id.clone(),
                    tags: entry.tags.clone(),
                    spoken: entry.spoken.clone(),
                    written: entry.written.clone(),
                    text: line.text.clone(),
                    outcome: line.outcome.clone(),
                    spoken_errors: scores.spoken.into(),
                    written_errors: scores.written.map(WrittenScore::from),
                    names: scores.names.map(NameScore::from),
                }
            })
            .collect();
        Self::new(header, rows)
    }

    pub fn new(header: Header, rows: Vec<Row>) -> Result<Self, ResultsError> {
        super::corpus::validate_name(&header.corpus)
            .map_err(|error| ResultsError::Mismatch(error.to_string()))?;
        let entries = &header.job.entries;
        if rows.len() != entries.len() {
            return Err(ResultsError::Mismatch(format!(
                "{} rows for {} entries",
                rows.len(),
                entries.len()
            )));
        }
        let mut seen = HashSet::with_capacity(rows.len());
        for (row, entry) in rows.iter().zip(entries) {
            if entry_id(entry) != Some(row.id.as_str()) {
                return Err(ResultsError::Mismatch(format!(
                    "row {} where {} was due",
                    row.id,
                    entry.display()
                )));
            }
            if row.spoken_errors.words.checked_total().is_none()
                || row.written_errors.is_some_and(|score| {
                    score.words.checked_total().is_none()
                        || score.punctuation.checked_total().is_none()
                })
            {
                return Err(ResultsError::Mismatch(format!(
                    "edit count overflow for {}",
                    row.id
                )));
            }
            if !seen.insert(&row.id) {
                return Err(ResultsError::Mismatch(format!(
                    "repeated recording {}",
                    row.id
                )));
            }
        }
        Ok(Self { header, rows })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn failures(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| matches!(row.outcome, Outcome::Failed(_)))
            .count()
    }

    pub fn without_host(mut self) -> Self {
        self.header.provenance.host = None;
        self
    }

    /// Writes a new file in one step, refusing one already there.
    pub fn write(&self, path: &Path) -> Result<(), ResultsError> {
        write_jsonl(path, &self.lines()).map_err(|source| ResultsError::Artifact {
            path: path.to_owned(),
            source,
        })
    }

    /// Replacement requires an exact round trip through the results reader.
    pub fn replace(&self, path: &Path) -> Result<(), ResultsError> {
        let io = |source| ResultsError::Io {
            path: path.to_owned(),
            source,
        };
        let folder = path
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(folder).map_err(io)?;
        let mut pending = tempfile::NamedTempFile::new_in(folder).map_err(io)?;
        for line in self.lines() {
            serde_json::to_writer(&mut pending, &line).map_err(|source| {
                ResultsError::Artifact {
                    path: path.to_owned(),
                    source: source.into(),
                }
            })?;
            pending.write_all(b"\n").map_err(io)?;
        }
        pending.as_file().sync_all().map_err(io)?;
        if Self::load(pending.path())?.fingerprint()? != self.fingerprint()? {
            return Err(ResultsError::Changed {
                path: path.to_owned(),
            });
        }
        pending.persist(path).map_err(|error| io(error.error))?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, ResultsError> {
        let text = fs::read_to_string(path).map_err(|source| ResultsError::Io {
            path: path.to_owned(),
            source,
        })?;
        let malformed = |line: usize| {
            move |source| ResultsError::Malformed {
                path: path.to_owned(),
                line,
                source,
            }
        };
        let mut lines = text.lines();
        let first = lines
            .next()
            .ok_or_else(|| ResultsError::Mismatch(format!("{} is empty", path.display())))?;
        let mut header: serde_json::Value = serde_json::from_str(first).map_err(malformed(1))?;
        let schema = header.get("schema").and_then(serde_json::Value::as_u64);
        if schema != Some(u64::from(SCHEMA)) {
            return Err(ResultsError::Unsupported {
                path: path.to_owned(),
                found: schema,
            });
        }
        if let Some(fields) = header.as_object_mut() {
            fields.remove("schema");
        }
        let header = Header::deserialize(header).map_err(malformed(1))?;
        let rows = lines
            .enumerate()
            .map(|(index, line)| serde_json::from_str(line).map_err(malformed(index + 2)))
            .collect::<Result<_, _>>()?;
        Self::new(header, rows)
    }

    fn lines(&self) -> Vec<Line<'_>> {
        std::iter::once(Line::Header(Stamped {
            schema: SCHEMA,
            header: &self.header,
        }))
        .chain(self.rows.iter().map(Line::Row))
        .collect()
    }

    fn fingerprint(&self) -> Result<String, ResultsError> {
        fingerprint_value(&self.lines()).map_err(ResultsError::Fingerprint)
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Line<'a> {
    Header(Stamped<'a>),
    Row(&'a Row),
}

#[derive(Serialize)]
struct Stamped<'a> {
    schema: u32,
    #[serde(flatten)]
    header: &'a Header,
}

#[derive(Debug, thiserror::Error)]
pub enum ResultsError {
    #[error("results file {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("results file {}", path.display())]
    Artifact {
        path: PathBuf,
        #[source]
        source: ArtifactError,
    },
    #[error("failed to fingerprint results")]
    Fingerprint(#[source] ArtifactError),
    #[error("results file {} line {line} is malformed", path.display())]
    Malformed {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("results file {} has schema {found:?}; this bench reads schema {SCHEMA}", path.display())]
    Unsupported { path: PathBuf, found: Option<u64> },
    #[error("results do not answer their job: {0}")]
    Mismatch(String),
    #[error("results written to replace {} did not read back unchanged", path.display())]
    Changed { path: PathBuf },
}

#[cfg(test)]
pub(crate) fn fixture(label: &str, backend: &str, rows: &[(&str, usize)]) -> Results {
    let header = Header {
        provenance: Provenance::capture().unwrap(),
        job: ScoredJob {
            depth: DepthKind::Model,
            delivery: None,
            backend: backend.to_owned(),
            entries: rows
                .iter()
                .map(|(id, _)| PathBuf::from(format!("{id}.wav")))
                .collect(),
        },
        readout: ScoredReadout {
            build: Build {
                label: Some(label.to_owned()),
                commit: Some(format!("{label}-commit")),
                dirty: Some(false),
                version: "0.13.0".to_owned(),
            },
            model: ScoredModel {
                name: PathBuf::from("tiny"),
                files: vec![ModelFile {
                    name: PathBuf::from("model.bin"),
                    bytes: 75,
                    sha256: "weights".to_owned(),
                }],
            },
            device: Device::Cpu,
            language: "en".to_owned(),
            writing: None,
            stride_ms: None,
            load_ms: 1_000,
        },
        readout_sha256: "readout".to_owned(),
        driver_sha256: "driver".to_owned(),
        corpus: "librispeech".to_owned(),
        corpus_sha256: "corpus".to_owned(),
        scorer_sha256: "scorer".to_owned(),
        driver_wall_ms: 3_000,
        audio_ms: 20_000,
    };
    let rows = rows
        .iter()
        .map(|(id, errors)| Row {
            id: (*id).to_owned(),
            tags: vec!["short".to_owned()],
            spoken: "the words".to_owned(),
            written: None,
            text: format!("heard with {errors} errors"),
            outcome: Outcome::Heard,
            spoken_errors: SpokenScore {
                words: Edits {
                    substitutions: *errors,
                    ..Edits::default()
                },
                reference_words: 10,
            },
            written_errors: None,
            names: None,
        })
        .collect();
    Results::new(header, rows).unwrap()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn written_results_load_back_unchanged_and_private() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .join("HEAD-model-librispeech-whisper.jsonl");
        let results = fixture("HEAD", "whisper", &[("a", 1), ("b", 0)]);

        results.write(&path).unwrap();

        assert_eq!(Results::load(&path).unwrap(), results);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(results.write(&path).is_err(), "an existing file stays");
    }

    #[test]
    fn another_schema_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("results.jsonl");
        fixture("HEAD", "whisper", &[("a", 1)])
            .write(&path)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        fs::write(
            &path,
            text.replacen(&format!("\"schema\":{SCHEMA}"), "\"schema\":9", 1),
        )
        .unwrap();

        assert!(matches!(
            Results::load(&path),
            Err(ResultsError::Unsupported { found: Some(9), .. })
        ));
    }

    #[test]
    fn a_saved_edit_total_cannot_wrap_to_zero() {
        let mut results = fixture("HEAD", "whisper", &[("a", 0)]);
        results.rows[0].written_errors = Some(WrittenScore {
            words: Edits {
                substitutions: 1,
                insertions: usize::MAX,
                ..Default::default()
            },
            ..Default::default()
        });
        assert!(matches!(
            Results::new(results.header, results.rows),
            Err(ResultsError::Mismatch(_))
        ));
    }

    #[test]
    fn a_saved_corpus_name_cannot_redirect_rescoring() {
        let mut results = fixture("HEAD", "whisper", &[("a", 1)]);
        results.header.corpus = "../other".to_owned();

        assert!(matches!(
            Results::new(results.header, results.rows),
            Err(ResultsError::Mismatch(_))
        ));
    }

    #[test]
    fn repeated_recordings_are_refused_even_if_the_header_repeats_them() {
        let mut results = fixture("HEAD", "whisper", &[("a", 1), ("b", 2)]);
        results.header.job.entries[1] = "a.wav".into();
        results.rows[1].id = "a".into();

        assert!(matches!(
            Results::new(results.header, results.rows),
            Err(ResultsError::Mismatch(_))
        ));
    }

    #[test]
    fn rows_that_skip_an_entry_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("results.jsonl");
        fixture("HEAD", "whisper", &[("a", 1), ("b", 2)])
            .write(&path)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let kept: Vec<&str> = text.lines().take(2).collect();
        fs::write(&path, kept.join("\n") + "\n").unwrap();

        assert!(matches!(
            Results::load(&path),
            Err(ResultsError::Mismatch(_))
        ));
    }

    #[test]
    fn replacing_overwrites_in_one_step() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("baseline.jsonl");
        fs::write(&path, "old").unwrap();
        let results = fixture("HEAD", "whisper", &[("a", 1)]).without_host();

        results.replace(&path).unwrap();

        let saved = Results::load(&path).unwrap();
        assert_eq!(saved, results);
        assert_eq!(saved.header().provenance.host, None);
    }

    #[test]
    fn a_results_file_names_no_folder_of_the_machine_that_ran_it() {
        use aria_bench_driver::Delivery;

        use crate::speech::matrix::{Depths, Matrix, Shared};
        use crate::speech::{corpus, driver};

        let directory = tempfile::tempdir().unwrap();
        let corpus_dir = directory.path().join("short");
        fs::create_dir_all(corpus_dir.join("project")).unwrap();
        fs::write(corpus_dir.join("dictionary.txt"), "Adzviser\n").unwrap();
        let python = directory.path().join("python3");
        fs::write(&python, "").unwrap();
        let matrix = Matrix::new(
            vec![driver::fake(&directory.path().join("HEAD"))],
            Depths::Named(vec![DepthKind::Vocabulary]),
            vec![corpus::fixture(&corpus_dir, &["a"])],
            vec!["parakeet-mlx".to_owned()],
            vec![Delivery::Streaming],
            Shared {
                application: None,
                model: Some(directory.path().join("parakeet")),
                device: None,
                python: Some(python),
                agreement: None,
            },
        )
        .unwrap();
        let cell = matrix.cells().next().unwrap();
        let recorded = fixture("HEAD", "parakeet-mlx", &[("a", 0)]).header.readout;
        let readout = ReadoutHeader {
            build: recorded.build,
            model: aria_bench_driver::ModelIdentity {
                path: directory.path().join("parakeet"),
                files: recorded.model.files,
            },
            device: recorded.device,
            language: recorded.language,
            writing: recorded.writing,
            stride_ms: recorded.stride_ms,
            load_ms: recorded.load_ms,
        };
        let header = Header::new(
            &cell,
            &readout,
            "readout".to_owned(),
            Provenance::capture().unwrap(),
            "scorer".to_owned(),
            Duration::from_secs(1),
        );
        let row = fixture("HEAD", "parakeet-mlx", &[("a", 0)]).rows.remove(0);
        let results = Results::new(header, vec![row]).unwrap();
        let path = directory.path().join("results.jsonl");

        results.write(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains(&*directory.path().to_string_lossy()),
            "{text}"
        );
        assert!(text.contains("\"name\":\"parakeet\""), "{text}");
        assert!(text.contains("\"entries\":[\"a.wav\"]"), "{text}");
        assert_eq!(Results::load(&path).unwrap(), results);
    }
}
