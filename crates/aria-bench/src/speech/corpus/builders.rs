mod demand;
mod joined;
mod noise;
mod pins;
mod test_clean;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use aria_kit::audio::{ResampleError, WavError};
use aria_kit::primitives::cancel::CancelToken;
use aria_testkit::artifact::ArtifactError;

use crate::fetch::FetchError;
use crate::librispeech::{self, LibrispeechError, Speaker, Subset};
use joined::Spacing;
use noise::Mixer;

use super::{Corpus, CorpusError, DICTIONARY, EntryError, Line, MANIFEST, PROJECT};

const AUDIO: &str = "wav";
const MANIFEST_PART_PREFIX: &str = ".manifest-";
const SHORT_WORDS: usize = 5;
const SMALL: &str = include_str!("../../../corpus/librispeech-small.txt");
const SHORT: &str = include_str!("../../../corpus/librispeech-short.tsv");
const LONG: &str = include_str!("../../../corpus/librispeech-long.tsv");
const PAUSE: &str = include_str!("../../../corpus/librispeech-pause.tsv");

pub enum Kind {
    /// Reuses pinned test-clean recordings.
    Librispeech {
        archive: PathBuf,
    },
    LibrispeechSmall {
        archive: PathBuf,
        full: PathBuf,
    },
    Prose {
        fixtures: PathBuf,
    },
    Dictation {
        fixtures: PathBuf,
    },
    /// Mixes DEMAND noise into a source corpus.
    Noisy {
        from: Corpus,
        noise: PathBuf,
        /// Speech-to-noise ratio in decibels.
        snr_db: f64,
    },
    LeadIn {
        from: Corpus,
    },
    /// Limits utterances to five words.
    Short {
        archive: PathBuf,
    },
    /// Joins utterances from one speaker.
    Long {
        archive: PathBuf,
    },
    /// Inserts silence between joined utterances.
    Pause {
        archive: PathBuf,
    },
}

impl Kind {
    pub fn name(&self) -> String {
        match self {
            Self::Librispeech { .. } => "librispeech".to_owned(),
            Self::LibrispeechSmall { .. } => "librispeech-small".to_owned(),
            Self::Prose { .. } => "prose".to_owned(),
            Self::Dictation { .. } => "dictation".to_owned(),
            Self::Noisy { snr_db, .. } => format!("noisy-{snr_db}db"),
            Self::LeadIn { .. } => "lead3s".to_owned(),
            Self::Short { .. } => "short".to_owned(),
            Self::Long { .. } => "long".to_owned(),
            Self::Pause { .. } => "pause".to_owned(),
        }
    }
}

pub fn build(kind: &Kind, folder: &Path, cancel: &CancelToken) -> Result<Corpus, BuildError> {
    let folder = &destination(folder)?;
    let listed = |archive: &Path, to: &Path, shared, rows: &[pins::Row<'_>]| {
        build_listed(
            shared,
            rows,
            to,
            || Ok(librispeech::download(archive, Subset::TestClean, cancel)?),
            test_clean::decoder(archive, cancel),
            cancel,
        )
    };
    let librispeech = |archive: &Path, to: &Path| {
        listed(archive, to, Vec::new(), &pins::parse(test_clean::LIST)?)
    };
    match kind {
        Kind::Librispeech { archive } => librispeech(archive, folder),
        Kind::LibrispeechSmall { archive, full } => {
            let corpus = librispeech(archive, &destination(full)?)?;
            let (shared, extra) = sample(&corpus, SMALL, SHORT)?;
            listed(archive, folder, shared, &extra)
        }
        Kind::Prose { fixtures } => {
            let lines = fixture_lines(&fixtures.join("prose.tsv"))?;
            Staging::create(folder)?.finish(&lines, cancel)
        }
        Kind::Dictation { fixtures } => {
            let lines = fixture_lines(&fixtures.join("dictation.tsv"))?;
            let staging = Staging::create(folder)?;
            create_dir(&staging.dir.path().join(PROJECT).join("cloud-sync"))?;
            let dictionary = fixtures.join(DICTIONARY);
            fs::copy(&dictionary, staging.dir.path().join(DICTIONARY))
                .map_err(io_error(&dictionary))?;
            staging.finish(&lines, cancel)
        }
        Kind::Noisy {
            from,
            noise,
            snr_db,
        } => {
            let mixer = Mixer::load(demand::fetch(noise, cancel)?, *snr_db)?;
            build_noisy(from, folder, cancel, |position, path, to| {
                mixer.mix(position, path, to)
            })
        }
        Kind::LeadIn { from } => build_noisy(from, folder, cancel, noise::lead_in()),
        Kind::Short { archive } if folder.try_exists().map_err(io_error(folder))? => {
            listed(archive, folder, Vec::new(), &pins::parse(SHORT)?)
        }
        Kind::Short { archive } => {
            let speakers = test_clean(archive, cancel)?;
            let decode = test_clean::decoder(archive, cancel);
            build_short(SHORT, &speakers, folder, decode, cancel)
        }
        Kind::Long { archive } if folder.try_exists().map_err(io_error(folder))? => {
            reuse_joined(LONG, Spacing::Normal, archive, folder, cancel)
        }
        Kind::Long { archive } => {
            let speakers = test_clean(archive, cancel)?;
            let decode = test_clean::decoder(archive, cancel);
            joined::build(LONG, &speakers, Spacing::Normal, folder, decode, cancel)
        }
        Kind::Pause { archive } if folder.try_exists().map_err(io_error(folder))? => {
            reuse_joined(PAUSE, Spacing::Long, archive, folder, cancel)
        }
        Kind::Pause { archive } => {
            let speakers = test_clean(archive, cancel)?;
            let decode = test_clean::decoder(archive, cancel);
            joined::build(PAUSE, &speakers, Spacing::Long, folder, decode, cancel)
        }
    }
}

fn reuse_joined(
    list: &str,
    spacing: Spacing,
    archive: &Path,
    folder: &Path,
    cancel: &CancelToken,
) -> Result<Corpus, BuildError> {
    let rows = pins::parse(list)?;
    let mut speakers = None;
    let mut decode = test_clean::decoder(archive, cancel);
    build_listed(
        Vec::new(),
        &rows,
        folder,
        || Ok(()),
        |id, wav| {
            let loaded = match &speakers {
                Some(loaded) => loaded,
                None => speakers.insert(test_clean(archive, cancel)?),
            };
            joined::write_chapter(loaded, id, spacing, wav, &mut decode, cancel)
        },
        cancel,
    )
}

fn destination(path: &Path) -> Result<PathBuf, BuildError> {
    let folder = std::path::absolute(path).map_err(io_error(path))?;
    super::folder_name(&folder).map_err(BuildError::Destination)?;
    Ok(folder)
}

fn test_clean(archive: &Path, cancel: &CancelToken) -> Result<Vec<Speaker>, BuildError> {
    librispeech::download(archive, Subset::TestClean, cancel)?;
    Ok(librispeech::speakers(archive, Subset::TestClean)?)
}

/// CI caches the WAV folder separately from the manifest.
fn build_listed(
    mut lines: Vec<Line>,
    rows: &[pins::Row<'_>],
    folder: &Path,
    download: impl FnOnce() -> Result<(), BuildError>,
    mut decode: impl FnMut(&str, &Path) -> Result<(), BuildError>,
    cancel: &CancelToken,
) -> Result<Corpus, BuildError> {
    let audio = folder.join(AUDIO);
    let shared = lines.len();
    lines.extend(
        rows.iter()
            .map(|row| Line::new(audio.join(format!("{}.wav", row.id)), row.text)),
    );
    let recordings = rows.iter().zip(&lines[shared..]);
    let pins = recordings
        .clone()
        .map(|(row, line)| (line.path.as_path(), row.sha256))
        .collect();
    check_in_place(folder, &lines, &pins)?;
    create_dir(&audio)?;
    let mut download = Some(download);
    for (row, line) in recordings {
        check_cancel(cancel)?;
        pins::ensure(row, &line.path, |wav| {
            if let Some(download) = download.take() {
                download()?;
            }
            decode(row.id, wav)
        })?;
    }
    check_cancel(cancel)?;
    write_manifest(folder, &lines)?;
    Corpus::load(folder).map_err(BuildError::Load)
}

fn sample<'a>(
    full: &Corpus,
    ids: &str,
    short: &'a str,
) -> Result<(Vec<Line>, Vec<pins::Row<'a>>), BuildError> {
    let mut wanted: HashSet<_> = ids.lines().collect();
    if wanted.is_empty() || wanted.len() != ids.lines().count() {
        return Err(BuildError::InvalidSample);
    }
    let shared = full
        .entries()
        .iter()
        .filter(|entry| wanted.remove(entry.id.as_str()))
        .map(|entry| Line::new(entry.path.clone(), &entry.spoken))
        .collect();
    let extra = pins::parse(short)?
        .into_iter()
        .filter(|row| wanted.remove(row.id))
        .collect();
    if !wanted.is_empty() {
        return Err(BuildError::InvalidSample);
    }
    Ok((shared, extra))
}

/// Rebuilding through a link could overwrite unrelated files.
fn check_in_place(
    folder: &Path,
    built: &[Line],
    pins: &HashMap<&Path, &str>,
) -> Result<(), BuildError> {
    let foreign = || BuildError::Exists {
        path: folder.to_owned(),
    };
    match fs::symlink_metadata(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(io_error(folder)(error)),
        Ok(metadata) if !metadata.is_dir() => return Err(foreign()),
        Ok(_) => {}
    }
    let audio = folder.join(AUDIO);
    let mut recordings = Vec::new();
    let mut has_manifest = false;
    for (path, kind) in folder_entries(folder)? {
        if path == audio && kind.is_dir() {
            recordings = folder_entries(&audio)?;
        } else if path == folder.join(MANIFEST) && kind.is_file() {
            let text = fs::read_to_string(&path).map_err(io_error(&path))?;
            if text != manifest_text(built)? {
                return Err(foreign());
            }
            has_manifest = true;
        } else if !(kind.is_file() && is_part(&path, MANIFEST_PART_PREFIX)) {
            return Err(foreign());
        }
    }
    for (wav, kind) in recordings {
        if !kind.is_file() {
            return Err(foreign());
        }
        if is_part(&wav, pins::PART_PREFIX) {
            continue;
        }
        let sha256 = pins.get(wav.as_path()).ok_or_else(foreign)?;
        if !has_manifest && !pins::pinned(&wav, sha256)? {
            return Err(foreign());
        }
    }
    Ok(())
}

fn folder_entries(folder: &Path) -> Result<Vec<(PathBuf, fs::FileType)>, BuildError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(folder).map_err(io_error(folder))? {
        let entry = entry.map_err(io_error(folder))?;
        let kind = entry.file_type().map_err(io_error(&entry.path()))?;
        entries.push((entry.path(), kind));
    }
    Ok(entries)
}

fn is_part(path: &Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(prefix))
}

fn fixture_lines(manifest: &Path) -> Result<Vec<Line>, BuildError> {
    let manifest = std::path::absolute(manifest).map_err(io_error(manifest))?;
    let fixtures = manifest.parent().expect("a fixture manifest has a parent");
    let text = fs::read_to_string(&manifest).map_err(io_error(&manifest))?;
    let mut lines = Vec::new();
    for (index, row) in text.lines().enumerate() {
        let line = Line::from_fixture(row, fixtures).map_err(|reason| {
            BuildError::Load(CorpusError::Entry {
                manifest: manifest.clone(),
                line: index + 1,
                reason,
            })
        })?;
        lines.push(line);
    }
    Ok(lines)
}

fn build_noisy(
    from: &Corpus,
    folder: &Path,
    cancel: &CancelToken,
    mut write: impl FnMut(usize, &Path, &Path) -> Result<(), BuildError>,
) -> Result<Corpus, BuildError> {
    let staging = Staging::create(folder)?;
    let mut lines = Vec::with_capacity(from.entries().len());
    for (position, entry) in from.entries().iter().enumerate() {
        check_cancel(cancel)?;
        let audio = staging.audio(&entry.id);
        write(position, &entry.path, &audio.staged)?;
        lines.push(Line {
            path: audio.path,
            spoken: entry.spoken.clone(),
            written: entry.written.clone(),
            tags: entry.tags.clone(),
        });
    }
    if let Some(project) = from.vocabulary().project() {
        copy_tree(&project.path, &staging.dir.path().join(PROJECT))?;
    }
    if let Some(dictionary) = from.vocabulary().dictionary() {
        let to = staging.dir.path().join(DICTIONARY);
        fs::copy(&dictionary.path, &to).map_err(io_error(&to))?;
    }
    staging.finish(&lines, cancel)
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), BuildError> {
    fs::create_dir(to).map_err(io_error(to))?;
    for entry in fs::read_dir(from).map_err(io_error(from))? {
        let entry = entry.map_err(io_error(from))?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().map_err(io_error(&source))?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(&source).map_err(io_error(&source))?;
            std::os::unix::fs::symlink(link, &target).map_err(io_error(&target))?;
        } else {
            fs::copy(&source, &target).map_err(io_error(&target))?;
        }
    }
    Ok(())
}

fn build_short(
    list: &str,
    speakers: &[Speaker],
    folder: &Path,
    mut decode: impl FnMut(&str, &Path) -> Result<(), BuildError>,
    cancel: &CancelToken,
) -> Result<Corpus, BuildError> {
    let mut pins = pins::List::parse(list)?;
    let staging = Staging::create(folder)?;
    let mut lines = Vec::new();
    for (id, spoken) in short_utterances(speakers) {
        check_cancel(cancel)?;
        let audio = staging.audio(id);
        pins.ensure(id, spoken, &audio.staged, |wav| decode(id, wav))?;
        lines.push(Line::new(audio.path, spoken));
    }
    pins.finish()?;
    staging.finish(&lines, cancel)
}

fn short_utterances(speakers: &[Speaker]) -> impl Iterator<Item = (&str, &str)> {
    speakers
        .iter()
        .flat_map(|speaker| &speaker.chapters)
        .flat_map(|chapter| &chapter.utterances)
        .filter(|(_, spoken)| spoken.split_whitespace().count() <= SHORT_WORDS)
        .map(|(id, spoken)| (id.as_str(), spoken.as_str()))
}

fn check_cancel(cancel: &CancelToken) -> Result<(), BuildError> {
    if cancel.is_cancelled() {
        return Err(BuildError::Cancelled);
    }
    Ok(())
}

fn write_manifest(folder: &Path, lines: &[Line]) -> Result<(), BuildError> {
    let text = manifest_text(lines)?;
    let manifest = folder.join(MANIFEST);
    let mut part = tempfile::Builder::new()
        .prefix(MANIFEST_PART_PREFIX)
        .tempfile_in(folder)
        .map_err(io_error(folder))?;
    part.write_all(text.as_bytes())
        .map_err(io_error(part.path()))?;
    part.persist(&manifest)
        .map_err(|error| io_error(&manifest)(error.error))?;
    Ok(())
}

fn manifest_text(lines: &[Line]) -> Result<String, BuildError> {
    if lines.is_empty() {
        return Err(BuildError::Empty);
    }
    lines
        .iter()
        .map(|line| {
            line.encode().map_err(|reason| BuildError::Line {
                path: line.path.clone(),
                reason,
            })
        })
        .collect()
}

struct Staging {
    folder: PathBuf,
    dir: tempfile::TempDir,
}

struct StagedAudio {
    staged: PathBuf,
    path: PathBuf,
}

impl Staging {
    fn create(folder: &Path) -> Result<Self, BuildError> {
        if folder.try_exists().map_err(io_error(folder))? {
            return Err(BuildError::Exists {
                path: folder.to_owned(),
            });
        }
        let parent = folder.parent().unwrap_or(Path::new("/"));
        fs::create_dir_all(parent).map_err(io_error(parent))?;
        // Same parent, so the final rename never crosses a filesystem.
        let dir = tempfile::Builder::new()
            .prefix(".corpus-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .map_err(io_error(parent))?;
        let audio = dir.path().join(AUDIO);
        fs::create_dir(&audio).map_err(io_error(&audio))?;
        Ok(Self {
            folder: folder.to_owned(),
            dir,
        })
    }

    fn audio(&self, id: &str) -> StagedAudio {
        let name = format!("{id}.wav");
        StagedAudio {
            staged: self.dir.path().join(AUDIO).join(&name),
            path: self.folder.join(AUDIO).join(name),
        }
    }

    fn finish(self, lines: &[Line], cancel: &CancelToken) -> Result<Corpus, BuildError> {
        check_cancel(cancel)?;
        write_manifest(self.dir.path(), lines)?;
        check_cancel(cancel)?;
        fs::rename(self.dir.path(), &self.folder).map_err(io_error(&self.folder))?;
        let _moved = self.dir.keep();
        Corpus::load(&self.folder).map_err(BuildError::Load)
    }
}

fn create_dir(path: &Path) -> Result<(), BuildError> {
    fs::create_dir_all(path).map_err(io_error(path))
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> BuildError + '_ {
    move |source| BuildError::Io {
        path: path.to_owned(),
        source,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error(transparent)]
    Destination(CorpusError),

    #[error("{} already exists; remove it to build it again", path.display())]
    Exists { path: PathBuf },

    #[error("line {line} of the pin list needs an id, a sha256, and a text")]
    MalformedList { line: usize },

    #[error("the pin list doesn't list {id} next, with the words it says")]
    Unlisted { id: String },

    #[error("{id} produced bytes the pin list does not pin")]
    Unpinned { id: String },

    #[error("the pin list's {id} wasn't built")]
    Unbuilt { id: String },

    #[error(transparent)]
    Fetch(FetchError),

    #[error(transparent)]
    Librispeech(LibrispeechError),

    #[error("no noise recordings to mix")]
    NoNoise,

    #[error("{} is empty or silent where it was drawn; it cannot be scaled to any SNR", path.display())]
    SilentNoise { path: PathBuf },

    #[error(transparent)]
    Wav(#[from] WavError),

    #[error(transparent)]
    Resample(#[from] ResampleError),

    #[error(transparent)]
    Hash(#[from] ArtifactError),

    #[error("librispeech-small needs unique recording IDs from the full or short corpus")]
    InvalidSample,

    #[error("the build made no entries")]
    Empty,

    #[error("the manifest line for {} can't be written", path.display())]
    Line {
        path: PathBuf,
        #[source]
        reason: EntryError,
    },

    #[error("failed to access {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("the corpus built doesn't load")]
    Load(#[source] CorpusError),

    #[error("cancelled")]
    Cancelled,
}

impl From<FetchError> for BuildError {
    fn from(error: FetchError) -> Self {
        match error {
            FetchError::Cancelled => Self::Cancelled,
            error => Self::Fetch(error),
        }
    }
}

impl From<LibrispeechError> for BuildError {
    fn from(error: LibrispeechError) -> Self {
        match error {
            LibrispeechError::Cancelled => Self::Cancelled,
            LibrispeechError::Fetch(error) => error.into(),
            error => Self::Librispeech(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use aria_kit::audio::{Clip, canonical_samples, encode_wav, read_wav, write_wav};

    use std::cell::Cell;

    use super::pins::tests::sha256;
    use super::*;
    use crate::librispeech::{Chapter, Gender};

    const SPEECH: f32 = 0.25;

    fn speech(seconds: u64) -> Vec<f32> {
        vec![SPEECH; samples(seconds)]
    }

    fn samples(seconds: u64) -> usize {
        canonical_samples(Duration::from_secs(seconds)) as usize
    }

    fn pin(samples: &[f32]) -> String {
        sha256(&encode_wav(samples).unwrap())
    }

    fn speaker(id: u32, chapter: u32, utterances: &[(&str, &str)]) -> Speaker {
        Speaker {
            id,
            gender: Gender::Female,
            chapters: vec![Chapter {
                id: chapter,
                utterances: utterances
                    .iter()
                    .map(|(id, spoken)| ((*id).to_owned(), (*spoken).to_owned()))
                    .collect(),
            }],
        }
    }

    fn decoding(length: impl Fn(&str) -> u64) -> impl FnMut(&str, &Path) -> Result<(), BuildError> {
        move |id, wav| {
            write_wav(wav, &Clip::canonical(vec![SPEECH; samples(length(id))])).unwrap();
            Ok(())
        }
    }

    fn manifest(folder: &Path) -> String {
        fs::read_to_string(folder.join(MANIFEST)).unwrap()
    }

    fn listed_corpus() -> (String, Vec<u8>) {
        let bytes = encode_wav(&speech(1)).unwrap();
        let pin = sha256(&bytes);
        let list = format!("1089-1-0000\t{pin}\tHE HOPED\n1188-2-0000\t{pin}\tYOU WILL\n");
        (list, bytes)
    }

    fn writing(bytes: &[u8]) -> impl Fn(&str, &Path) -> Result<(), BuildError> + Copy + '_ {
        move |_, wav| {
            fs::write(wav, bytes).unwrap();
            Ok(())
        }
    }

    fn build_fixture(folder: &Path, list: &str, bytes: &[u8]) -> Result<Corpus, BuildError> {
        let rows = pins::parse(list).unwrap();
        let write = writing(bytes);
        build_listed(Vec::new(), &rows, folder, || Ok(()), write, &never())
    }

    fn never() -> CancelToken {
        CancelToken::never()
    }

    #[test]
    fn dictation_supplies_written_references_and_vocabulary() {
        let root = tempfile::tempdir().unwrap();
        let kind = Kind::Dictation {
            fixtures: Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/dictation"),
        };
        let corpus = build(&kind, &root.path().join(kind.name()), &never()).unwrap();
        assert!(corpus.entries().iter().all(|entry| entry.written.is_some()));
        assert_eq!(
            corpus.vocabulary().names(),
            ["Express", "ZephyrKit", "cloud-sync"]
        );
    }

    #[test]
    fn the_listed_corpus_keeps_pinned_audio_and_loads_with_four_columns() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("librispeech");
        let (list, bytes) = listed_corpus();
        let rows = pins::parse(&list).unwrap();
        let write = writing(&bytes);

        let downloads = Cell::new(0);
        let download = || {
            downloads.set(downloads.get() + 1);
            Ok(())
        };
        let cached = || panic!("a cached corpus needs no archive");

        let built = build_listed(Vec::new(), &rows, &folder, download, write, &never()).unwrap();
        let again = build_listed(
            Vec::new(),
            &rows,
            &folder,
            cached,
            |id, _| panic!("{id} is pinned"),
            &never(),
        )
        .unwrap();

        let audio = folder.join(AUDIO);
        assert_eq!(
            manifest(&folder),
            format!(
                "{}\tHE HOPED\t\t\n{}\tYOU WILL\t\t\n",
                audio.join("1089-1-0000.wav").display(),
                audio.join("1188-2-0000.wav").display()
            )
        );
        assert_eq!(built.entries()[1].spoken, "YOU WILL");
        assert_eq!(downloads.get(), 1, "downloaded once, for the first WAV");
        assert_eq!(again.sha256(), built.sha256());
    }

    #[test]
    fn the_small_sample_reuses_full_recordings_and_caches_only_extra_short_ones() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("librispeech-small");
        let (list, bytes) = listed_corpus();
        let rows = pins::parse(&list).unwrap();
        let write = writing(&bytes);
        let full = build_listed(
            Vec::new(),
            &rows,
            &root.path().join("librispeech"),
            || Ok(()),
            write,
            &never(),
        )
        .unwrap();
        let short = format!("{list}1199-3-0000\t{}\tTHIRD\n", sha256(&bytes));
        for ids in ["", "missing", "1089-1-0000\n1089-1-0000"] {
            assert!(matches!(
                sample(&full, ids, &short),
                Err(BuildError::InvalidSample)
            ));
        }
        let ids = "1199-3-0000\n1089-1-0000";
        let (shared, extra) = sample(&full, ids, &short).unwrap();
        let built = build_listed(shared, &extra, &folder, || Ok(()), write, &never()).unwrap();
        assert_eq!(built.entries()[0], full.entries()[0]);
        assert_eq!(
            built.entries()[1].path,
            folder.join(AUDIO).join("1199-3-0000.wav")
        );
    }

    #[test]
    fn the_small_sample_covers_distinct_speakers_and_every_short_length() {
        let full = pins::parse(test_clean::LIST).unwrap();
        let short = pins::parse(SHORT).unwrap();
        let ids: Vec<_> = SMALL.lines().collect();
        let speakers: HashSet<_> = ids.iter().map(|id| id.split_once('-').unwrap().0).collect();
        assert_eq!(speakers.len(), ids.len());
        assert!(
            ids.iter()
                .all(|id| full.iter().chain(&short).any(|row| row.id == *id))
        );
        let lengths: HashSet<_> = short
            .iter()
            .filter(|row| ids.contains(&row.id))
            .map(|row| row.text.split_whitespace().count())
            .collect();
        assert_eq!(lengths, (1..=SHORT_WORDS).collect());
    }

    #[test]
    fn the_listed_corpus_builds_only_into_a_folder_it_could_have_written() {
        let root = tempfile::tempdir().unwrap();
        let (list, bytes) = listed_corpus();
        let cached = root.path().join("cached");
        fs::create_dir_all(cached.join(AUDIO)).unwrap();
        fs::write(cached.join(AUDIO).join("1089-1-0000.wav"), &bytes).unwrap();
        let mine = root.path().join("mine");
        fs::create_dir(&mine).unwrap();
        let other = mine.join("other.wav");
        write_wav(&other, &Clip::canonical(speech(1))).unwrap();
        let hand_made = Line::new(other, "my own words").encode().unwrap();
        fs::write(mine.join(MANIFEST), &hand_made).unwrap();

        let from_cache = build_fixture(&cached, &list, &bytes);
        let over_mine = build_fixture(&mine, &list, &bytes);

        assert_eq!(from_cache.unwrap().entries().len(), 2);
        assert!(matches!(over_mine, Err(BuildError::Exists { .. })));
        assert_eq!(manifest(&mine), hand_made);
        assert!(!mine.join(AUDIO).exists());
    }

    #[test]
    fn an_interrupted_decode_does_not_block_the_next_build() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("librispeech");
        let audio = folder.join(AUDIO);
        fs::create_dir_all(&audio).unwrap();
        let (list, bytes) = listed_corpus();
        let rows = pins::parse(&list).unwrap();
        let wav = root.path().join("1089-1-0000.wav");
        let interrupted = pins::ensure(&rows[0], &wav, |part| {
            fs::write(audio.join(part.file_name().unwrap()), b"partial").unwrap();
            Err(BuildError::Cancelled)
        });
        assert!(matches!(interrupted, Err(BuildError::Cancelled)));

        let corpus = build_fixture(&folder, &list, &bytes);

        assert_eq!(corpus.unwrap().entries().len(), rows.len());
    }

    #[test]
    fn a_matching_filename_alone_does_not_authorize_replacing_a_recording() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("short");
        let audio = folder.join(AUDIO);
        fs::create_dir_all(&audio).unwrap();
        let (list, bytes) = listed_corpus();
        let rows = pins::parse(&list).unwrap();
        let edited = audio.join("1188-2-0000.wav");
        fs::write(&edited, b"mine").unwrap();

        let result = build_listed(
            Vec::new(),
            &rows,
            &folder,
            || panic!("check the entire folder before downloading"),
            writing(&bytes),
            &never(),
        );

        assert!(matches!(result, Err(BuildError::Exists { .. })));
        assert_eq!(fs::read(&edited).unwrap(), b"mine");
        assert!(!audio.join("1089-1-0000.wav").exists());
    }

    #[test]
    fn a_matching_manifest_allows_repair_without_writing_through_hard_links() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("short");
        let (list, bytes) = listed_corpus();
        build_fixture(&folder, &list, &bytes).unwrap();
        let wav = folder.join(AUDIO).join("1089-1-0000.wav");
        let other = root.path().join("other.wav");
        fs::write(&wav, b"stale").unwrap();
        fs::hard_link(&wav, &other).unwrap();

        build_fixture(&folder, &list, &bytes).unwrap();

        assert_eq!(fs::read(wav).unwrap(), bytes);
        assert_eq!(fs::read(other).unwrap(), b"stale");
    }

    #[test]
    fn a_folder_holding_what_the_build_never_writes_is_kept() {
        let (list, bytes) = listed_corpus();
        type Plant = fn(&Path, &Path);
        let cases: [(&str, Plant); 6] = [
            ("a linked corpus folder", |folder, _| {
                let target = folder.with_file_name("target");
                fs::rename(folder, &target).unwrap();
                std::os::unix::fs::symlink(target, folder).unwrap();
            }),
            ("a tagged manifest", |folder, _| {
                let tagged = manifest(folder).replacen("\t\t\n", "\t\taccent\n", 1);
                fs::write(folder.join(MANIFEST), tagged).unwrap();
            }),
            ("a linked WAV", |folder, sentinel| {
                let wav = folder.join(AUDIO).join("1089-1-0000.wav");
                fs::remove_file(&wav).unwrap();
                std::os::unix::fs::symlink(sentinel, wav).unwrap();
            }),
            ("a linked manifest part", |folder, sentinel| {
                let part = folder.join(format!("{MANIFEST_PART_PREFIX}left"));
                std::os::unix::fs::symlink(sentinel, part).unwrap();
            }),
            ("a linked recording part", |folder, sentinel| {
                let part = folder
                    .join(AUDIO)
                    .join(format!("{}left", pins::PART_PREFIX));
                std::os::unix::fs::symlink(sentinel, part).unwrap();
            }),
            ("a manifest missing a row", |folder, _| {
                let manifest = fs::read_to_string(folder.join(MANIFEST)).unwrap();
                let first = manifest.lines().next().unwrap();
                fs::write(folder.join(MANIFEST), format!("{first}\n")).unwrap();
            }),
        ];
        for (planted, plant) in cases {
            let root = tempfile::tempdir().unwrap();
            let folder = root.path().join("librispeech");
            let sentinel = root.path().join("sentinel");
            fs::write(&sentinel, "keep me").unwrap();
            build_fixture(&folder, &list, &bytes).unwrap();
            plant(&folder, &sentinel);
            let before = manifest(&folder);

            let again = build_fixture(&folder, &list, &bytes);

            assert!(
                matches!(again, Err(BuildError::Exists { .. })),
                "{planted}: {again:?}"
            );
            assert_eq!(
                fs::read_to_string(&sentinel).unwrap(),
                "keep me",
                "{planted}"
            );
            assert_eq!(manifest(&folder), before, "{planted}");
        }
    }

    #[test]
    fn an_unusable_corpus_name_is_refused_before_building() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("bad name");
        let kind = Kind::Librispeech {
            archive: root.path().join("archive"),
        };
        let cancel = CancelToken::new();
        cancel.cancel();

        let built = build(&kind, &folder, &cancel);

        assert!(!folder.exists());
        assert!(matches!(built, Err(BuildError::Destination(_))));
    }

    #[test]
    fn a_cancelled_download_is_a_cancelled_build() {
        let root = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();
        let fetch =
            || crate::fetch::download("https://127.0.0.1:1/a", &root.path().join("a"), &cancel);

        let fetched = fetch().map_err(BuildError::from);
        let read = fetch().map_err(|error| BuildError::from(LibrispeechError::from(error)));

        assert!(matches!(fetched, Err(BuildError::Cancelled)), "{fetched:?}");
        assert!(matches!(read, Err(BuildError::Cancelled)), "{read:?}");
    }

    #[test]
    fn a_cancelled_listed_build_publishes_no_manifest() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("librispeech");
        let (list, bytes) = listed_corpus();
        let rows = pins::parse(&list).unwrap();
        let cancel = CancelToken::new();
        let write_then_cancel = |_: &str, wav: &Path| {
            fs::write(wav, &bytes).unwrap();
            cancel.cancel();
            Ok(())
        };

        let built = build_listed(
            Vec::new(),
            &rows,
            &folder,
            || Ok(()),
            write_then_cancel,
            &cancel,
        );

        assert!(matches!(built, Err(BuildError::Cancelled)), "{built:?}");
        assert!(!folder.join(MANIFEST).exists());
    }

    #[test]
    fn short_checks_the_restored_folder_before_accessing_the_archive() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("short");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(MANIFEST), "foreign").unwrap();
        let kind = Kind::Short {
            archive: folder.join(MANIFEST),
        };

        let result = build(&kind, &folder, &never());

        assert!(matches!(result, Err(BuildError::Exists { .. })));
        assert_eq!(manifest(&folder), "foreign");
    }

    #[test]
    fn short_keeps_only_pinned_utterances_of_five_words_or_fewer() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("short");
        let speakers = [
            speaker(
                61,
                70968,
                &[
                    ("61-70968-0000", "ONE TWO THREE FOUR FIVE"),
                    ("61-70968-0001", "ONE TWO THREE FOUR FIVE SIX"),
                ],
            ),
            speaker(121, 121726, &[("121-121726-0000", "HELLO")]),
        ];
        let pin = pin(&speech(1));
        let list = format!(
            "61-70968-0000\t{pin}\tONE TWO THREE FOUR FIVE\n121-121726-0000\t{pin}\tHELLO\n"
        );

        let corpus = build_short(&list, &speakers, &folder, decoding(|_| 1), &never()).unwrap();

        let ids: Vec<&str> = corpus.entries().iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["61-70968-0000", "121-121726-0000"]);
        assert_eq!(
            manifest(&folder).lines().next().unwrap(),
            format!(
                "{}\tONE TWO THREE FOUR FIVE\t\t",
                folder.join(AUDIO).join("61-70968-0000.wav").display()
            )
        );
    }

    #[test]
    fn audio_its_pin_list_doesnt_pin_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let corpora = root.path().join("corpora");
        let speakers = [speaker(121, 121726, &[("121-121726-0000", "HELLO")])];
        let list = format!("121-121726-0000\t{}\tHELLO\n", pin(&speech(2)));

        let built = build_short(
            &list,
            &speakers,
            &corpora.join("short"),
            decoding(|_| 1),
            &never(),
        );

        assert!(
            matches!(
                built,
                Err(BuildError::Unpinned { ref id }) if id == "121-121726-0000"
            ),
            "{built:?}"
        );
        assert_eq!(fs::read_dir(&corpora).unwrap().count(), 0);
    }

    #[test]
    fn a_short_build_cancelled_between_entries_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let corpora = root.path().join("corpora");
        let speakers = [speaker(
            121,
            121726,
            &[("121-121726-0000", "HELLO"), ("121-121726-0001", "AGAIN")],
        )];
        let pin = pin(&speech(1));
        let list = format!("121-121726-0000\t{pin}\tHELLO\n121-121726-0001\t{pin}\tAGAIN\n");
        let cancel = CancelToken::new();
        let mut decode = decoding(|_| 1);
        let decode_then_cancel = |id: &str, wav: &Path| {
            decode(id, wav)?;
            cancel.cancel();
            Ok(())
        };

        let built = build_short(
            &list,
            &speakers,
            &corpora.join("short"),
            decode_then_cancel,
            &cancel,
        );

        assert!(matches!(built, Err(BuildError::Cancelled)), "{built:?}");
        assert_eq!(fs::read_dir(&corpora).unwrap().count(), 0);
    }

    #[test]
    fn long_and_pause_join_one_chapter_per_speaker_within_the_window() {
        let root = tempfile::tempdir().unwrap();
        let speakers = [
            speaker(121, 5, &[("121-5-0000", "TOO SHORT")]),
            speaker(237, 9, &[("237-9-0000", "ALONE")]),
            speaker(2094, 1, &[("2094-1-0000", "TOO"), ("2094-1-0001", "LONG")]),
            speaker(
                1089,
                134686,
                &[
                    ("1089-134686-0000", "FIRST"),
                    ("1089-134686-0001", "SECOND"),
                    ("1089-134686-0002", "UNHEARD"),
                ],
            ),
        ];
        let seconds = |id: &str| match id {
            "121-5-0000" => 30,
            "237-9-0000" => 95,
            "2094-1-0000" | "2094-1-0001" => 60,
            _ => 50,
        };
        let paused = [speech(50), vec![0.0; samples(3)], speech(50)].concat();
        let list = |first: &[f32]| {
            format!(
                "1089-134686\t{}\tFIRST SECOND\n237-9\t{}\tALONE\n",
                pin(first),
                pin(&speech(95))
            )
        };
        let recording = |corpus: &Corpus, index: usize| {
            read_wav(&corpus.entries()[index].path)
                .unwrap()
                .into_samples()
        };

        let long = joined::build(
            &list(&speech(100)),
            &speakers,
            Spacing::Normal,
            &root.path().join("long"),
            decoding(seconds),
            &never(),
        )
        .unwrap();
        let pause = joined::build(
            &list(&paused),
            &speakers,
            Spacing::Long,
            &root.path().join("pause"),
            decoding(seconds),
            &never(),
        )
        .unwrap();

        for corpus in [&long, &pause] {
            let ids: Vec<&str> = corpus.entries().iter().map(|e| e.id.as_str()).collect();
            assert_eq!(ids, ["1089-134686", "237-9"], "speaker IDs sort as text");
            assert_eq!(corpus.entries()[0].spoken, "FIRST SECOND");
        }
        assert_eq!(recording(&long, 0), speech(100));
        assert_eq!(recording(&pause, 0), paused);
    }

    #[test]
    fn a_lead_in_matches_the_opening_level_and_preserves_the_phrase() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let mut samples = speech(1);
        samples[..1_600].fill(0.03125);
        let mut lines = String::new();
        for id in ["a", "b"] {
            let path = source.join(format!("{id}.wav"));
            write_wav(&path, &Clip::canonical(samples.clone())).unwrap();
            lines.push_str(&Line::new(path, "hello").encode().unwrap());
        }
        fs::write(source.join(MANIFEST), lines).unwrap();
        let kind = Kind::LeadIn {
            from: Corpus::load(&source).unwrap(),
        };
        let first = build(&kind, &root.path().join(kind.name()), &never()).unwrap();
        let again = build(&kind, &root.path().join("again"), &never()).unwrap();

        assert_ne!(
            first.entries()[0].audio_sha256,
            first.entries()[1].audio_sha256
        );
        for (entry, repeated) in first.entries().iter().zip(again.entries()) {
            assert_eq!(entry.audio_sha256, repeated.audio_sha256);
            let clip = read_wav(&entry.path).unwrap();
            let (noise, phrase) = clip.samples().split_at(48_000);
            assert_eq!(phrase, samples);
            let rms = (noise.iter().map(|s| s * s).sum::<f32>() / noise.len() as f32).sqrt();
            assert!((rms - 0.03125).abs() < 0.001);
            assert!(noise.iter().any(|&s| s < 0.0));
        }
    }

    #[test]
    fn a_noisy_corpus_keeps_each_entrys_references_tags_and_vocabulary() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("dictation");
        fs::create_dir(&source).unwrap();
        let mut lines = String::new();
        for id in ["a", "b"] {
            let path = source.join(format!("{id}.wav"));
            write_wav(&path, &Clip::canonical(speech(1))).unwrap();
            let line = Line {
                path,
                spoken: "open the file".to_owned(),
                written: Some("Open the file.".to_owned()),
                tags: vec!["short".to_owned(), "command".to_owned()],
            };
            lines.push_str(&line.encode().unwrap());
        }
        fs::write(source.join(MANIFEST), lines).unwrap();
        fs::create_dir_all(source.join(PROJECT).join("aria-kit")).unwrap();
        fs::write(
            source.join(PROJECT).join("aria-kit/lib.rs"),
            "pub fn x() {}",
        )
        .unwrap();
        fs::write(source.join(DICTIONARY), "Adzviser\n").unwrap();
        let from = Corpus::load(&source).unwrap();
        let noise = root.path().join("noise");
        fs::create_dir(&noise).unwrap();
        let hum: Vec<f32> = (0..8_000).map(|i| (i as f32 / 7.0).sin() * 0.1).collect();
        write_wav(noise.join("hum.wav"), &Clip::canonical(hum)).unwrap();
        let mixer = Mixer::load(vec![noise.join("hum.wav")], 10.0).unwrap();
        let folder = root.path().join("noisy-10db");

        let mix = |position, path: &Path, to: &Path| mixer.mix(position, path, to);
        let noisy_corpus = build_noisy(&from, &folder, &never(), mix).unwrap();
        assert_eq!(
            fs::metadata(&folder).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let again = build_noisy(&from, &folder, &never(), mix);

        for (mixed, clean) in noisy_corpus.entries().iter().zip(from.entries()) {
            assert_eq!(mixed.id, clean.id);
            assert_eq!(
                (&mixed.spoken, &mixed.written, &mixed.tags),
                (&clean.spoken, &clean.written, &clean.tags)
            );
            assert_ne!(mixed.audio_sha256, clean.audio_sha256);
            assert!(mixed.path.starts_with(&folder));
        }
        let (mixed, clean) = (noisy_corpus.vocabulary(), from.vocabulary());
        assert_eq!(mixed.names(), clean.names());
        assert_eq!(
            mixed.project().map(|pinned| &pinned.sha256),
            clean.project().map(|pinned| &pinned.sha256)
        );
        assert_eq!(
            mixed.dictionary().map(|pinned| &pinned.sha256),
            clean.dictionary().map(|pinned| &pinned.sha256)
        );
        assert!(matches!(again, Err(BuildError::Exists { .. })));
    }

    #[test]
    fn a_line_the_manifest_cant_carry_publishes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let corpora = root.path().join("corpora");
        let staging = Staging::create(&corpora.join("short")).unwrap();
        let audio = staging.audio("a");
        write_wav(&audio.staged, &Clip::canonical(speech(1))).unwrap();

        let built = staging.finish(&[Line::new(audio.path, "two\twords")], &never());

        assert!(
            matches!(
                built,
                Err(BuildError::Line {
                    reason: EntryError::Unencodable,
                    ..
                })
            ),
            "{built:?}"
        );
        assert_eq!(fs::read_dir(&corpora).unwrap().count(), 0);
    }

    #[test]
    fn long_and_pause_reuse_restored_wav_folders_without_the_archive() {
        for (spacing, name) in [(Spacing::Normal, "long"), (Spacing::Long, "pause")] {
            let root = tempfile::tempdir().unwrap();
            let folder = root.path().join(name);
            let audio = folder.join(AUDIO);
            fs::create_dir_all(&audio).unwrap();
            let clip = Clip::canonical(speech(1));
            let mut rows = String::new();
            for id in ["1-10", "2-20"] {
                let wav = audio.join(format!("{id}.wav"));
                write_wav(&wav, &clip).unwrap();
                let hash = sha256(&fs::read(&wav).unwrap());
                rows.push_str(&format!("{id}\t{hash}\tSPOKEN TEXT\n"));
            }
            let absent_archive = root.path().join("no-archive");

            let corpus = reuse_joined(&rows, spacing, &absent_archive, &folder, &never()).unwrap();
            assert_eq!(corpus.entries().len(), 2);
            assert!(folder.join(MANIFEST).is_file());

            // A second run with manifest.tsv already in place also reuses it.
            let again = reuse_joined(&rows, spacing, &absent_archive, &folder, &never()).unwrap();
            assert_eq!(again.entries().len(), 2);

            // A foreign file in the restored folder is refused.
            fs::write(folder.join("foreign.txt"), "stray").unwrap();
            let refused = reuse_joined(&rows, spacing, &absent_archive, &folder, &never());
            assert!(matches!(refused, Err(BuildError::Exists { .. })));
        }
    }
}
