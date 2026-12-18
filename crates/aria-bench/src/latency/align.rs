//! Aligns a corpus's spoken words with Montreal Forced Aligner and writes an
//! alignment file for every entry that has none.
//!
//! MFA runs outside the bench, from the user's own install. It reads a folder
//! of WAV files and `.lab` transcripts named alike, and writes a TextGrid per
//! file. Entries that already have an alignment are left alone, so a corpus
//! can be aligned in parts or by hand. Each file takes its written forms from
//! the entry's written reference when the reference fits the spoken words.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::process::{Bounds, Capture, RunError, run};

use super::Alignment;
use super::alignment::Unplaced;
use super::textgrid::word_samples;
use crate::speech::corpus::{Corpus, CorpusEntry};

const VERSION_TIMEOUT: Duration = Duration::from_secs(60);
/// MFA aligns a few hundred recordings a minute, so this covers corpora far
/// beyond the bench's while still ending a hung aligner.
const ALIGN_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const OUTPUT_LIMIT: usize = 64 * 1024;

/// How to run MFA.
#[derive(Debug, Clone)]
pub struct Aligner {
    pub program: PathBuf,
    pub dictionary: String,
    pub acoustic_model: String,
}

/// What an alignment pass did.
#[derive(Debug, Default)]
pub struct Aligned {
    pub files: Vec<PathBuf>,
    pub already_aligned: usize,
    /// Entry IDs whose written reference didn't fit their spoken words, so
    /// their alignment keeps spoken forms, with where it didn't fit.
    pub spoken_forms: Vec<(String, Unplaced)>,
    /// Entry IDs the aligner could not place, with the reason.
    pub failed: Vec<(String, String)>,
}

#[derive(Debug, thiserror::Error)]
pub enum AlignError {
    #[error("failed to prepare the aligner's input in {}", path.display())]
    Input {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to run {}", program.display())]
    Run {
        program: PathBuf,
        #[source]
        source: RunError,
    },
    #[error("`{command}` failed: {status}")]
    Failed { command: String, status: String },
}

/// Aligns every entry of `corpus` that lacks an alignment file.
pub fn align(
    corpus: &Corpus,
    aligner: &Aligner,
    cancel: &CancelToken,
) -> Result<Aligned, AlignError> {
    let mut aligned = Aligned::default();
    let pending: Vec<&CorpusEntry> = corpus
        .entries()
        .iter()
        .filter(|entry| {
            let exists = Alignment::path(corpus, entry).exists();
            aligned.already_aligned += usize::from(exists);
            !exists
        })
        .collect();
    if pending.is_empty() {
        return Ok(aligned);
    }

    let version = output(
        Command::new(&aligner.program).arg("version"),
        &aligner.program,
        VERSION_TIMEOUT,
        cancel,
    )?;
    let identity = format!(
        "montreal-forced-aligner {} dictionary={} acoustic_model={}",
        version.trim(),
        aligner.dictionary,
        aligner.acoustic_model
    );
    let staging = tempfile::tempdir().map_err(|source| AlignError::Input {
        path: std::env::temp_dir(),
        source,
    })?;
    let input = staging.path().join("input");
    let textgrids = staging.path().join("output");
    link_input(&input, &pending).map_err(|source| AlignError::Input {
        path: input.clone(),
        source,
    })?;
    output(
        &mut align_command(aligner, staging.path(), &input, &textgrids),
        &aligner.program,
        ALIGN_TIMEOUT,
        cancel,
    )?;
    convert(corpus, &pending, &textgrids, &identity, &mut aligned);
    Ok(aligned)
}

/// Keeps MFA's working copy inside `staging`, whose drop removes it, rather
/// than under its default `~/Documents/MFA`.
fn align_command(aligner: &Aligner, staging: &Path, input: &Path, textgrids: &Path) -> Command {
    let mut command = Command::new(&aligner.program);
    command
        .args([
            "align",
            "--clean",
            "--single_speaker",
            "--temporary_directory",
        ])
        .arg(staging.join("mfa"))
        .arg(input)
        .arg(&aligner.dictionary)
        .arg(&aligner.acoustic_model)
        .arg(textgrids);
    command
}

/// Links each entry's audio under its ID, beside its spoken transcript.
fn link_input(input: &Path, entries: &[&CorpusEntry]) -> io::Result<()> {
    fs::create_dir(input)?;
    for entry in entries {
        std::os::unix::fs::symlink(&entry.path, input.join(format!("{}.wav", entry.id)))?;
        fs::write(input.join(format!("{}.lab", entry.id)), &entry.spoken)?;
    }
    Ok(())
}

fn convert(
    corpus: &Corpus,
    entries: &[&CorpusEntry],
    textgrids: &Path,
    identity: &str,
    aligned: &mut Aligned,
) {
    let mut found = Vec::new();
    collect_textgrids(textgrids, &mut found);
    for entry in entries {
        let name = format!("{}.TextGrid", entry.id);
        let result = found
            .iter()
            .find(|path| path.file_name().is_some_and(|file| *file == *name))
            .ok_or_else(|| "the aligner wrote no TextGrid for it".to_owned())
            .and_then(|path| fs::read_to_string(path).map_err(|error| error.to_string()))
            .and_then(|textgrid| {
                word_samples(&textgrid, &entry.spoken).map_err(|error| error.to_string())
            })
            .and_then(|words| {
                Alignment::write(corpus, entry, identity, words)
                    .map_err(|error| aria_kit::primitives::error_chain(&error))
            });
        match result {
            Ok((path, unplaced)) => {
                aligned.files.push(path);
                if let Some(unplaced) = unplaced {
                    aligned.spoken_forms.push((entry.id.clone(), unplaced));
                }
            }
            Err(reason) => aligned.failed.push((entry.id.clone(), reason)),
        }
    }
}

fn collect_textgrids(folder: &Path, found: &mut Vec<PathBuf>) {
    let Ok(children) = fs::read_dir(folder) else {
        return;
    };
    for child in children.flatten() {
        let path = child.path();
        if path.is_dir() {
            collect_textgrids(&path, found);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "TextGrid")
        {
            found.push(path);
        }
    }
}

fn output(
    command: &mut Command,
    program: &Path,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<String, AlignError> {
    let shown = format!("{command:?}");
    let bounds = Bounds {
        timeout,
        stdout: Capture::KeepTail(OUTPUT_LIMIT),
        stderr: Capture::KeepTail(OUTPUT_LIMIT),
    };
    let ran = run(command, &[], bounds, cancel).map_err(|source| AlignError::Run {
        program: program.to_owned(),
        source,
    })?;
    if !ran.status.success() {
        return Err(AlignError::Failed {
            command: shown,
            status: format!(
                "{}: {}",
                ran.status,
                String::from_utf8_lossy(&ran.stderr).trim()
            ),
        });
    }
    Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::latency::score::{Delivered, Reference, score_trial};
    use crate::speech::corpus::fixture;

    /// Writes a TextGrid that places each `.lab` word in its own tenth of a
    /// second, except for entries named `drop`, which it skips.
    const FAKE_MFA: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
case "$1" in
  version) echo "3.2.1"; exit 0 ;;
  align) ;;
  *) exit 2 ;;
esac
[ "$2" = --clean ] && [ "$3" = --single_speaker ] && [ "$4" = --temporary_directory ] || exit 2
input="$6"; out="$9"
mkdir -p "$out/speaker"
for lab in "$input"/*.lab; do
  id=$(basename "$lab" .lab)
  [ "$id" = drop ] && continue
  {
    echo 'item []:'
    echo '    item [1]:'
    echo '        name = "words"'
    start=0
    i=1
    for word in $(cat "$lab"); do
      end=$(echo "$start + 0.1" | bc)
      echo "        intervals [$i]:"
      echo "            xmin = $start"
      echo "            xmax = $end"
      echo "            text = \"$word\""
      start=$end
      i=$((i + 1))
    done
  } > "$out/speaker/$id.TextGrid"
done
"#;

    #[test]
    fn mfa_keeps_its_working_files_inside_the_staging_folder() {
        let aligner = Aligner {
            program: PathBuf::from("mfa"),
            dictionary: "english_us_arpa".to_owned(),
            acoustic_model: "english_mfa".to_owned(),
        };
        let staging = Path::new("/staging");

        let command = align_command(
            &aligner,
            staging,
            &staging.join("input"),
            &staging.join("output"),
        );

        let args: Vec<_> = command.get_args().collect();
        assert_eq!(
            args,
            [
                "align",
                "--clean",
                "--single_speaker",
                "--temporary_directory",
                "/staging/mfa",
                "/staging/input",
                "english_us_arpa",
                "english_mfa",
                "/staging/output",
            ]
        );
    }

    #[test]
    fn every_unaligned_entry_gets_a_file_and_failures_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = fixture(dir.path(), &["kept", "one", "drop"]);
        let kept = &corpus.entries()[0];
        Alignment::write(&corpus, kept, "by hand", vec![("words".to_owned(), 0..10)]).unwrap();
        let program = dir.path().join("mfa");
        fs::write(&program, FAKE_MFA).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let aligner = Aligner {
            program,
            dictionary: "english_us_arpa".to_owned(),
            acoustic_model: "english_us_arpa".to_owned(),
        };

        let aligned = align(&corpus, &aligner, &CancelToken::never()).unwrap();
        assert_eq!(aligned.already_aligned, 1);
        assert_eq!(
            aligned.files,
            [Alignment::path(&corpus, &corpus.entries()[1])]
        );
        assert_eq!(aligned.failed.len(), 1);
        assert_eq!(aligned.failed[0].0, "drop");

        let one = Alignment::load(&corpus, &corpus.entries()[1])
            .unwrap()
            .unwrap();
        let typed = aria_bench_driver::OutputEdit {
            at_ns: 1_000_000_000,
            replaced: 0..0,
            inserted: "words of one".to_owned(),
        };
        // "words of one" ends 0.3 s in.
        let score = score_trial(
            Reference {
                alignment: &one,
                written: None,
                vocabulary: corpus.vocabulary(),
            },
            Delivered {
                edits: &[typed],
                final_text: "words of one",
                origin_ns: 0,
                padding: 0,
                press_ns: None,
                ready_ns: 0,
                release_ns: None,
                returned_ns: 0,
                trace: &crate::latency::Trace::default(),
            },
        )
        .unwrap();
        assert_eq!(score.words.last(), Some(&Some(700_000_000)));
    }
}
