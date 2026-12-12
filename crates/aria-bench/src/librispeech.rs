//! LibriSpeech distributes audiobook recordings under CC BY 4.0.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aria_kit::audio::CANONICAL_SAMPLE_RATE;
use aria_kit::primitives::cancel::CancelToken;

use crate::fetch::{self, FetchError, require, run_tool};

const ARCHIVES_URL: &str = "https://www.openslr.org/resources/12";
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DECODE_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) fn decode_utterance(
    speech: &Path,
    subset: Subset,
    id: &str,
    wav: &Path,
    cancel: &CancelToken,
) -> Result<(), LibrispeechError> {
    let recording = recording_for(speech, subset, id);
    if !recording.is_file() {
        return Err(LibrispeechError::MissingRecording(recording));
    }
    decode(&recording, wav, cancel)
}

/// A LibriSpeech subset of clean read speech, CC BY 4.0. Each holds its own
/// speakers, so one can fit what another is measured on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Subset {
    DevClean,
    DevOther,
    TestClean,
}

impl Subset {
    /// How many speakers the subset holds.
    pub(crate) fn readers(self) -> usize {
        match self {
            Self::DevClean | Self::TestClean => 40,
            Self::DevOther => 33,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::DevClean => "dev-clean",
            Self::DevOther => "dev-other",
            Self::TestClean => "test-clean",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Gender {
    Female,
    Male,
}

/// One reader and what they read, in id order.
#[derive(Debug)]
pub(crate) struct Speaker {
    pub id: u32,
    pub gender: Gender,
    pub chapters: Vec<Chapter>,
}

#[derive(Debug)]
pub(crate) struct Chapter {
    pub id: u32,
    /// Each utterance id and its transcript.
    pub utterances: Vec<(String, String)>,
}

/// Every speaker of `subset` in the extracted archive under `speech`, by id.
pub(crate) fn speakers(speech: &Path, subset: Subset) -> Result<Vec<Speaker>, LibrispeechError> {
    let root = speech.join("LibriSpeech");
    let listed = root.join("SPEAKERS.TXT");
    let genders = genders(
        &fs::read_to_string(&listed).map_err(io_error(&listed))?,
        subset,
    )?;
    let mut speakers = Vec::new();
    for (id, gender) in genders {
        let directory = root.join(subset.name()).join(id.to_string());
        let mut chapters = Vec::new();
        for chapter in numbered_dirs(&directory)? {
            let transcripts = directory
                .join(chapter.to_string())
                .join(format!("{id}-{chapter}.trans.txt"));
            let text = fs::read_to_string(&transcripts).map_err(io_error(&transcripts))?;
            chapters.push(Chapter {
                id: chapter,
                utterances: transcript(&text, id, chapter, &transcripts)?,
            });
        }
        speakers.push(Speaker {
            id,
            gender,
            chapters,
        });
    }
    Ok(speakers)
}

/// The readers of `subset` in `SPEAKERS.TXT`, by id.
fn genders(listed: &str, subset: Subset) -> Result<Vec<(u32, Gender)>, LibrispeechError> {
    let mut genders = Vec::new();
    for line in listed.lines().filter(|line| !line.starts_with(';')) {
        let fields: Vec<&str> = line.split('|').map(str::trim).collect();
        if fields.get(2) != Some(&subset.name()) {
            continue;
        }
        let unreadable = || LibrispeechError::Speakers(line.to_owned());
        let id = fields[0].parse().map_err(|_| unreadable())?;
        let gender = match fields[1] {
            "F" => Gender::Female,
            "M" => Gender::Male,
            _ => return Err(unreadable()),
        };
        genders.push((id, gender));
    }
    genders.sort_by_key(|(id, _)| *id);
    Ok(genders)
}

/// An utterance ID becomes a filename.
fn transcript(
    text: &str,
    speaker: u32,
    chapter: u32,
    path: &Path,
) -> Result<Vec<(String, String)>, LibrispeechError> {
    let folder = format!("{speaker}-{chapter}-");
    text.lines()
        .enumerate()
        .map(|(index, line)| {
            let malformed = || LibrispeechError::Transcript {
                path: path.to_owned(),
                line: index + 1,
            };
            let (id, words) = line.split_once(' ').ok_or_else(malformed)?;
            let number = id.strip_prefix(&folder).ok_or_else(malformed)?;
            if number.is_empty()
                || !number.bytes().all(|byte| byte.is_ascii_digit())
                || words.trim().is_empty()
            {
                return Err(malformed());
            }
            Ok((id.to_owned(), words.to_owned()))
        })
        .collect()
}

fn numbered_dirs(directory: &Path) -> Result<Vec<u32>, LibrispeechError> {
    let mut numbers: Vec<u32> = fs::read_dir(directory)
        .map_err(io_error(directory))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    numbers.sort_unstable();
    Ok(numbers)
}

/// Extract under the cache lock so concurrent runs cannot replace the same subset.
pub(crate) fn download(
    speech: &Path,
    subset: Subset,
    cancel: &CancelToken,
) -> Result<(), LibrispeechError> {
    create_dir(speech)?;
    let lock_path = speech.join("download.lock");
    let lock = fs::File::create(&lock_path).map_err(io_error(&lock_path))?;
    lock.lock().map_err(io_error(&lock_path))?;
    let extracted = speech.join("LibriSpeech");
    let readers = extracted.join(subset.name());
    if speakers_in(&readers) >= subset.readers() {
        return Ok(());
    }
    require("tar", "--version", cancel)?;
    require("ffmpeg", "-version", cancel)?;
    remove_dir(&readers)?;
    let staging = tempfile::Builder::new()
        .prefix(".download-")
        .tempdir_in(speech)
        .map_err(io_error(speech))?;
    let archive = staging.path().join(format!("{}.tar.gz", subset.name()));
    fetch::download(
        &format!("{ARCHIVES_URL}/{}.tar.gz", subset.name()),
        &archive,
        cancel,
    )?;
    let unpacked = staging.path().join("extracted");
    create_dir(&unpacked)?;
    let mut tar = Command::new("tar");
    tar.arg("-xzf").arg(&archive).arg("-C").arg(&unpacked);
    run_tool("tar", &mut tar, EXTRACT_TIMEOUT, cancel)?;
    create_dir(&extracted)?;
    let unpacked = unpacked.join("LibriSpeech");
    fs::rename(unpacked.join(subset.name()), &readers).map_err(io_error(&readers))?;
    // Every archive carries the list of every subset's speakers.
    let listed = extracted.join("SPEAKERS.TXT");
    fs::rename(unpacked.join("SPEAKERS.TXT"), &listed).map_err(io_error(&listed))
}

fn create_dir(path: &Path) -> Result<(), LibrispeechError> {
    fs::create_dir_all(path).map_err(io_error(path))
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> LibrispeechError + '_ {
    move |source| LibrispeechError::Io {
        path: path.to_owned(),
        source,
    }
}

fn remove_dir(path: &Path) -> Result<(), LibrispeechError> {
    match fs::remove_dir_all(path) {
        Err(source) if source.kind() != io::ErrorKind::NotFound => Err(io_error(path)(source)),
        _ => Ok(()),
    }
}

fn speakers_in(directory: &Path) -> usize {
    fs::read_dir(directory).map_or(0, |entries| {
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .count()
    })
}

/// LibriSpeech names a recording `<speaker>-<chapter>-<index>` and files it
/// under `<speaker>/<chapter>/`, so the id alone locates it.
fn recording_for(speech: &Path, subset: Subset, id: &str) -> PathBuf {
    let mut parts = id.splitn(3, '-');
    let speaker = parts.next().unwrap_or_default();
    let chapter = parts.next().unwrap_or_default();
    speech
        .join("LibriSpeech")
        .join(subset.name())
        .join(speaker)
        .join(chapter)
        .join(format!("{id}.flac"))
}

/// Writes the one WAV format capture accepts. Bitexact output omits the
/// encoder version, so every ffmpeg writes the same bytes.
fn decode(recording: &Path, wav: &Path, cancel: &CancelToken) -> Result<(), LibrispeechError> {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args(["-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(recording)
        .args(["-fflags", "+bitexact", "-map_metadata", "-1"])
        .args([
            "-ac",
            "1",
            "-ar",
            &CANONICAL_SAMPLE_RATE.to_string(),
            "-c:a",
            "pcm_s16le",
        ])
        .arg(wav);
    Ok(run_tool("ffmpeg", &mut ffmpeg, DECODE_TIMEOUT, cancel)?)
}

#[derive(Debug, thiserror::Error)]
pub enum LibrispeechError {
    #[error("the archive is missing {}", .0.display())]
    MissingRecording(PathBuf),

    #[error("SPEAKERS.TXT has an unreadable row: {0}")]
    Speakers(String),

    #[error("{} line {line} isn't `<speaker>-<chapter>-<index> WORDS` for its folder", path.display())]
    Transcript { path: PathBuf, line: usize },

    #[error("failed to access {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Fetch(#[from] FetchError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_line_must_name_its_own_folder() {
        let path = Path::new("1089-134686.trans.txt");
        let good = "1089-134686-0000 HE HOPED\n1089-134686-0001 STEW\n";

        assert_eq!(transcript(good, 1089, 134686, path).unwrap().len(), 2);
        for bad in [
            "1089-134687-0002 OTHER CHAPTER",
            "1188-134686-0002 OTHER SPEAKER",
            "1089-134686-../../x ESCAPES",
            "1089-134686- NO INDEX",
            "1089-134686-0002",
        ] {
            assert!(
                matches!(
                    transcript(&format!("{good}{bad}\n"), 1089, 134686, path),
                    Err(LibrispeechError::Transcript { line: 3, .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn only_test_clean_readers_are_listed_by_id() {
        let listed = ";ID  |SEX| SUBSET           |MINUTES| NAME\n\
                      237  | F | test-clean       | 8.02  | rachelellen\n\
                      14   | F | train-clean-360  | 25.03 | Kristin LeMoine\n\
                      61   | M | test-clean       | 8.08  | Paul-Gabriel Wiener\n";

        assert_eq!(
            genders(listed, Subset::TestClean).unwrap(),
            [(61, Gender::Male), (237, Gender::Female)]
        );
    }

    #[test]
    fn an_id_locates_its_recording_under_speaker_and_chapter() {
        assert_eq!(
            recording_for(Path::new("/speech"), Subset::TestClean, "1089-134686-0000"),
            Path::new("/speech/LibriSpeech/test-clean/1089/134686/1089-134686-0000.flac")
        );
    }
}
