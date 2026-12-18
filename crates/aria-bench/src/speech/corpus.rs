pub mod builders;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aria_bench_driver::{VocabularyFiles, entry_id};
use aria_indexer::dictionary::{Dictionary, DictionaryError};
use aria_kit::audio::{WavError, canonical_wav_duration};
use aria_testkit::artifact::{ArtifactError, fingerprint, fingerprint_value};
use serde::Serialize;

use super::score;
use super::score::{WrittenReferenceError, validate_written};

pub(crate) const MANIFEST: &str = "manifest.tsv";
const PROJECT: &str = "project";
const DICTIONARY: &str = "dictionary.txt";

#[derive(Debug, Clone)]
pub struct Corpus {
    folder: PathBuf,
    name: String,
    entries: Vec<CorpusEntry>,
    vocabulary: VocabularyInputs,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CorpusEntry {
    pub id: String,
    #[serde(skip)]
    pub path: PathBuf,
    pub audio_sha256: String,
    #[serde(skip)]
    pub duration: Duration,
    pub spoken: String,
    pub written: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VocabularyInputs {
    project: Option<Pinned>,
    dictionary: Option<Pinned>,
    names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pinned {
    #[serde(skip)]
    pub path: PathBuf,
    pub sha256: String,
}

pub fn validate_name(name: &str) -> Result<(), CorpusError> {
    if matches!(name, "." | "..") || !super::valid_label(name) {
        return Err(CorpusError::InvalidName {
            name: name.to_owned(),
        });
    }
    Ok(())
}

fn folder_name(dir: &Path) -> Result<&str, CorpusError> {
    let name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CorpusError::Unnamed {
            path: dir.to_owned(),
        })?;
    validate_name(name)?;
    Ok(name)
}

impl Corpus {
    pub fn load(dir: &Path) -> Result<Self, CorpusError> {
        if !dir.is_absolute() {
            return Err(CorpusError::Relative {
                path: dir.to_owned(),
            });
        }
        let name = folder_name(dir)?.to_owned();
        let manifest = dir.join(MANIFEST);
        let text = fs::read_to_string(&manifest).map_err(|source| CorpusError::Read {
            path: manifest.clone(),
            source,
        })?;
        let mut entries: Vec<CorpusEntry> = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let entry = entry(line).map_err(|reason| CorpusError::Entry {
                manifest: manifest.clone(),
                line: index + 1,
                reason,
            })?;
            if entries.iter().any(|seen| seen.id == entry.id) {
                return Err(CorpusError::Entry {
                    manifest,
                    line: index + 1,
                    reason: EntryError::Repeated(entry.id),
                });
            }
            entries.push(entry);
        }
        if entries.is_empty() {
            return Err(CorpusError::Empty { path: manifest });
        }
        let vocabulary = VocabularyInputs::load(dir)?;
        let sha256 = fingerprint_value(&Identity {
            entries: &entries,
            project: vocabulary.project.as_ref(),
            dictionary: vocabulary.dictionary.as_ref(),
        })
        .map_err(|source| CorpusError::Hash {
            path: dir.to_owned(),
            source,
        })?;
        Ok(Self {
            folder: dir.to_owned(),
            name,
            entries,
            vocabulary,
            sha256,
        })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn entries(&self) -> &[CorpusEntry] {
        &self.entries
    }

    pub fn vocabulary(&self) -> &VocabularyInputs {
        &self.vocabulary
    }

    /// Paths would make identical corpora differ across machines.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

#[derive(Serialize)]
struct Identity<'a> {
    entries: &'a [CorpusEntry],
    project: Option<&'a Pinned>,
    dictionary: Option<&'a Pinned>,
}

fn entry(text: &str) -> Result<CorpusEntry, EntryError> {
    let Line {
        path,
        spoken,
        written,
        tags,
    } = Line::decode(text)?;
    let id = entry_id(&path).ok_or(EntryError::Unnamed)?.to_owned();
    let duration = canonical_wav_duration(&path).map_err(EntryError::Audio)?;
    let audio_sha256 = fingerprint(&path).map_err(EntryError::Hash)?;
    Ok(CorpusEntry {
        id,
        path,
        audio_sha256,
        duration,
        spoken,
        written,
        tags,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub path: PathBuf,
    pub spoken: String,
    pub written: Option<String>,
    pub tags: Vec<String>,
}

impl Line {
    pub(crate) fn new(path: PathBuf, spoken: &str) -> Self {
        Self {
            path,
            spoken: spoken.to_owned(),
            written: None,
            tags: Vec::new(),
        }
    }

    pub(crate) fn encode(&self) -> Result<String, EntryError> {
        let text = format!(
            "{}\t{}\t{}\t{}",
            self.path.display(),
            self.spoken,
            self.written.as_deref().unwrap_or_default(),
            self.tags.join(",")
        );
        if text.contains(['\n', '\r']) {
            return Err(EntryError::Unencodable);
        }
        match Self::decode(&text) {
            Ok(line) if line == *self => Ok(text + "\n"),
            Ok(_) | Err(EntryError::Columns) => Err(EntryError::Unencodable),
            Err(reason) => Err(reason),
        }
    }

    fn decode(text: &str) -> Result<Self, EntryError> {
        let line = Self::parse(text)?;
        if !line.path.is_absolute() {
            return Err(EntryError::RelativeAudio);
        }
        Ok(line)
    }

    fn from_fixture(text: &str, fixtures: &Path) -> Result<Self, EntryError> {
        let mut line = Self::parse(text)?;
        if line.path.file_name() != Some(line.path.as_os_str()) {
            return Err(EntryError::FixtureName);
        }
        line.path = fixtures.join(line.path);
        Ok(line)
    }

    fn parse(text: &str) -> Result<Self, EntryError> {
        let mut columns = text.split('\t');
        let path = columns.next().ok_or(EntryError::Columns)?;
        let spoken = columns.next().ok_or(EntryError::Columns)?;
        let (written, tags) = match (columns.next(), columns.next(), columns.next()) {
            (None, None, None) => ("", ""),
            (Some(written), Some(tags), None) => (written, tags),
            _ => return Err(EntryError::Columns),
        };
        let path = PathBuf::from(path);
        if spoken.trim().is_empty() {
            return Err(EntryError::NoSpoken);
        }
        let written = match written {
            "" => None,
            written => {
                validate_written(written).map_err(EntryError::Written)?;
                Some(written.to_owned())
            }
        };
        let tags: Vec<String> = match tags {
            "" => Vec::new(),
            tags => tags.split(',').map(str::to_owned).collect(),
        };
        if tags.iter().any(String::is_empty) {
            return Err(EntryError::EmptyTag);
        }
        Ok(Self {
            path,
            spoken: spoken.to_owned(),
            written,
            tags,
        })
    }
}

impl VocabularyInputs {
    fn load(dir: &Path) -> Result<Self, CorpusError> {
        let mut inputs = Self::default();
        let mut project_names = Vec::new();
        let mut words = Vec::new();
        let project = dir.join(PROJECT);
        if exists(&project)? {
            if let Some(pointer) = git_pointer(&project)? {
                return Err(CorpusError::GitPointer { path: pointer });
            }
            project_names = read_project_names(&project)?;
            inputs.project = Some(pin(project)?);
        }
        let dictionary = dir.join(DICTIONARY);
        if exists(&dictionary)? {
            words = Dictionary::new(dictionary.clone())
                .words()
                .map_err(|source| CorpusError::Dictionary {
                    path: dictionary.clone(),
                    source,
                })?
                .unwrap_or_default();
            inputs.dictionary = Some(pin(dictionary)?);
        }
        inputs.names = score::name_list(project_names, words);
        Ok(inputs)
    }

    pub fn project(&self) -> Option<&Pinned> {
        self.project.as_ref()
    }

    pub fn dictionary(&self) -> Option<&Pinned> {
        self.dictionary.as_ref()
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn has_files(&self) -> bool {
        self.project.is_some() || self.dictionary.is_some()
    }
}

impl From<&VocabularyInputs> for VocabularyFiles {
    fn from(inputs: &VocabularyInputs) -> Self {
        Self {
            project: inputs.project.as_ref().map(|pinned| pinned.path.clone()),
            dictionary: inputs.dictionary.as_ref().map(|pinned| pinned.path.clone()),
        }
    }
}

/// A Git pointer can expose branch names outside the corpus hash.
fn git_pointer(folder: &Path) -> Result<Option<PathBuf>, CorpusError> {
    let read = |source| CorpusError::Read {
        path: folder.to_owned(),
        source,
    };
    for entry in fs::read_dir(folder).map_err(read)? {
        let entry = entry.map_err(read)?;
        let kind = entry.file_type().map_err(read)?;
        if entry.file_name() == ".git" && !kind.is_dir() {
            return Ok(Some(entry.path()));
        }
        if kind.is_dir()
            && let Some(pointer) = git_pointer(&entry.path())?
        {
            return Ok(Some(pointer));
        }
    }
    Ok(None)
}

fn exists(path: &Path) -> Result<bool, CorpusError> {
    path.try_exists().map_err(|source| CorpusError::Read {
        path: path.to_owned(),
        source,
    })
}

fn read_project_names(project: &Path) -> Result<Vec<String>, CorpusError> {
    let read = |source| CorpusError::Read {
        path: project.to_owned(),
        source,
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(project).map_err(read)? {
        let file_name = entry.map_err(read)?.file_name();
        let name = file_name.to_str().ok_or_else(|| CorpusError::Unnamed {
            path: project.join(&file_name),
        })?;
        if let Some(name) = score::project_name(name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

fn pin(path: PathBuf) -> Result<Pinned, CorpusError> {
    let sha256 = fingerprint(&path).map_err(|source| CorpusError::Hash {
        path: path.clone(),
        source,
    })?;
    Ok(Pinned { path, sha256 })
}

#[derive(Debug, thiserror::Error)]
pub enum CorpusError {
    #[error("corpus folder {} is not an absolute path", path.display())]
    Relative { path: PathBuf },

    #[error("{} has no UTF-8 name", path.display())]
    Unnamed { path: PathBuf },

    #[error(
        "invalid corpus name {name:?}: use ASCII letters, digits, `-`, `_`, or `.`, except `.` and `..`"
    )]
    InvalidName { name: String },

    #[error("failed to read {}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("{} line {line}: {reason}", manifest.display())]
    Entry {
        manifest: PathBuf,
        line: usize,
        #[source]
        reason: EntryError,
    },

    #[error("{} lists no entries; an empty corpus scores every build perfect", path.display())]
    Empty { path: PathBuf },

    #[error("failed to hash {}", path.display())]
    Hash {
        path: PathBuf,
        #[source]
        source: ArtifactError,
    },

    #[error("{} points to git data outside the corpus; give project/ its own .git folder", path.display())]
    GitPointer { path: PathBuf },

    #[error("failed to read the dictionary {}", path.display())]
    Dictionary {
        path: PathBuf,
        #[source]
        source: DictionaryError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum EntryError {
    #[error(
        "expected path and spoken text, optionally followed by written text and tags, separated by tabs"
    )]
    Columns,
    #[error("the audio path is not absolute")]
    RelativeAudio,
    #[error("expected a fixture filename without a directory")]
    FixtureName,
    #[error("the audio file has no usable stem to name the entry")]
    Unnamed,
    #[error("entry ID {0} repeats an earlier line")]
    Repeated(String),
    #[error("the spoken reference is empty")]
    NoSpoken,
    #[error("the written reference can't be scored")]
    Written(#[source] WrittenReferenceError),
    #[error("a tag is empty")]
    EmptyTag,
    #[error("a column holds a tab, a line break, or a comma within a tag")]
    Unencodable,
    #[error("the audio is not a WAV every driver reads")]
    Audio(#[source] WavError),
    #[error("the audio can't be hashed")]
    Hash(#[source] ArtifactError),
}

#[cfg(test)]
use aria_kit::audio::CANONICAL_SAMPLE_RATE;

#[cfg(test)]
pub(crate) fn fixture(dir: &Path, ids: &[&str]) -> Corpus {
    let rows: Vec<String> = ids
        .iter()
        .map(|id| {
            let path = silent_wav(dir, id, CANONICAL_SAMPLE_RATE, CANONICAL_SAMPLE_RATE / 2);
            Line::new(path, &format!("words of {id}")).encode().unwrap()
        })
        .collect();
    fs::write(dir.join(MANIFEST), rows.concat()).unwrap();
    Corpus::load(dir).unwrap()
}

#[cfg(test)]
fn silent_wav(dir: &Path, id: &str, sample_rate: u32, samples: u32) -> PathBuf {
    let path = dir.join(format!("{id}.wav"));
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&path, spec).unwrap();
    for _ in 0..samples {
        writer.write_sample(0_i16).unwrap();
    }
    writer.finalize().unwrap();
    // Replay rejects files others can write.
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus_dir() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("dictation");
        fs::create_dir(&path).unwrap();
        (directory, path)
    }

    #[test]
    fn a_four_column_manifest_loads_with_audio_hashes_and_durations() {
        let (_directory, dir) = corpus_dir();
        let audio = silent_wav(&dir, "a", CANONICAL_SAMPLE_RATE, CANONICAL_SAMPLE_RATE / 2);
        fs::write(
            dir.join(MANIFEST),
            format!(
                "{}\topen the file\tOpen the file.\tshort,command\n",
                audio.display()
            ),
        )
        .unwrap();

        let corpus = Corpus::load(&dir).unwrap();

        let entry = &corpus.entries()[0];
        assert_eq!(corpus.name(), "dictation");
        assert_eq!(entry.id, "a");
        assert_eq!(entry.duration, Duration::from_millis(500));
        assert_eq!(entry.audio_sha256, fingerprint(&audio).unwrap());
        assert_eq!(entry.written.as_deref(), Some("Open the file."));
        assert_eq!(entry.tags, ["short", "command"]);
        assert!(!corpus.vocabulary().has_files());
    }

    #[test]
    fn a_two_column_manifest_matches_a_run_without_written_references_or_tags() {
        let (_directory, dir) = corpus_dir();
        let corpus = fixture(&dir, &["a"]);
        assert_eq!(corpus.entries()[0].written, None);
        assert!(corpus.entries()[0].tags.is_empty());
        let audio = &corpus.entries()[0].path;
        fs::write(
            dir.join(MANIFEST),
            format!("{}\twords of a\n", audio.display()),
        )
        .unwrap();

        let legacy = Corpus::load(&dir).unwrap();
        assert_eq!(legacy.sha256(), corpus.sha256());
        assert_eq!(legacy.entries(), corpus.entries());
    }

    #[test]
    fn a_bad_entry_is_refused_by_line_number() {
        let (_directory, dir) = corpus_dir();
        let half = CANONICAL_SAMPLE_RATE / 2;
        let good = silent_wav(&dir, "good", CANONICAL_SAMPLE_RATE, half);
        let other = silent_wav(&dir, "other", CANONICAL_SAMPLE_RATE, half);
        let loud = silent_wav(&dir, "loud", 44_100, half);
        let empty = silent_wav(&dir, "empty", CANONICAL_SAMPLE_RATE, 0);
        let (good, other, loud, empty) = (
            good.display().to_string(),
            other.display().to_string(),
            loud.display().to_string(),
            empty.display().to_string(),
        );
        let first = format!("{good}\tthe words\t\t\n");
        type Refusal = fn(&EntryError) -> bool;
        let cases: [(&str, String, Refusal); 9] = [
            ("three columns", format!("{other}\tthe words\t\n"), |e| {
                matches!(e, EntryError::Columns)
            }),
            (
                "relative audio",
                "other.wav\tthe words\t\t\n".to_owned(),
                |e| matches!(e, EntryError::RelativeAudio),
            ),
            (
                "repeated ID",
                format!("{good}\tthe words\t\t\n"),
                |e| matches!(e, EntryError::Repeated(id) if id == "good"),
            ),
            ("no spoken words", format!("{other}\t \t\t\n"), |e| {
                matches!(e, EntryError::NoSpoken)
            }),
            (
                "an unended written reference",
                format!("{other}\tthe words\tThe words\t\n"),
                |e| matches!(e, EntryError::Written(WrittenReferenceError::Unended)),
            ),
            (
                "an unscored mark",
                format!("{other}\tthe words\tThe, words.\t\n"),
                |e| {
                    matches!(
                        e,
                        EntryError::Written(WrittenReferenceError::UnscoredMark(','))
                    )
                },
            ),
            (
                "missing audio",
                format!("{}\tthe words\t\t\n", dir.join("gone.wav").display()),
                |e| matches!(e, EntryError::Audio(_)),
            ),
            (
                "audio at 44.1 kHz",
                format!("{loud}\tthe words\t\t\n"),
                |e| matches!(e, EntryError::Audio(WavError::UnsupportedFormat { .. })),
            ),
            (
                "audio with no samples",
                format!("{empty}\tthe words\t\t\n"),
                |e| matches!(e, EntryError::Audio(WavError::Empty { .. })),
            ),
        ];
        for (label, second, refusal) in cases {
            fs::write(dir.join(MANIFEST), format!("{first}{second}")).unwrap();

            let reason = match Corpus::load(&dir) {
                Err(CorpusError::Entry {
                    line: 2, reason, ..
                }) => reason,
                Err(other) => panic!("{label}: refused for another reason: {other:?}"),
                Ok(_) => panic!("{label}: the manifest loaded"),
            };

            assert!(refusal(&reason), "{label}: {reason:?}");
        }
    }

    #[test]
    fn an_empty_manifest_is_refused() {
        let (_directory, dir) = corpus_dir();
        fs::write(dir.join(MANIFEST), "").unwrap();

        assert!(matches!(Corpus::load(&dir), Err(CorpusError::Empty { .. })));
    }

    #[test]
    fn vocabulary_inputs_name_dictionary_words_and_project_entries() {
        let (_directory, dir) = corpus_dir();
        let project = dir.join(PROJECT);
        fs::create_dir_all(project.join("aria-kit")).unwrap();
        fs::write(project.join("Cargo.toml"), "").unwrap();
        fs::write(project.join(".DS_Store"), "").unwrap();
        fs::write(dir.join(DICTIONARY), "# mine\nAdzviser\naria-kit\n").unwrap();
        let bare = fixture(&dir, &["a"]);
        fs::write(project.join("aria-kit/lib.rs"), "changed").unwrap();

        let changed = Corpus::load(&dir).unwrap();

        assert_eq!(
            changed.vocabulary().names(),
            ["Adzviser", "Cargo.toml", "aria-kit"]
        );
        assert_eq!(
            VocabularyFiles::from(changed.vocabulary()),
            VocabularyFiles {
                project: Some(project),
                dictionary: Some(dir.join(DICTIONARY)),
            }
        );
        assert_ne!(bare.sha256(), changed.sha256());
    }

    #[test]
    fn a_project_holding_a_git_pointer_is_refused() {
        let (_directory, dir) = corpus_dir();
        let member = dir.join(PROJECT).join("aria-kit");
        fs::create_dir_all(member.join("src/.git")).unwrap();
        fixture(&dir, &["a"]);
        fs::write(
            member.join(".git"),
            "gitdir: /elsewhere/.git/worktrees/kit\n",
        )
        .unwrap();

        let refused = Corpus::load(&dir);

        assert!(
            matches!(refused, Err(CorpusError::GitPointer { ref path }) if *path == member.join(".git"))
        );
    }

    #[test]
    fn the_corpus_hash_ignores_where_the_corpus_lives() {
        let (_first, one) = corpus_dir();
        let (_second, two) = corpus_dir();

        assert_eq!(
            fixture(&one, &["a", "b"]).sha256(),
            fixture(&two, &["a", "b"]).sha256()
        );
    }
}
