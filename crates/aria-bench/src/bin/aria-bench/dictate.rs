//! The `dictate` subcommand: recordings pressed through the streaming
//! dictation pipeline, with what it typed and when, scored against each
//! recording's reference text.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use aria_bench::dictate::{DecodeTally, Pace, press};
use aria_bench::stt::{Corpus, RecordWriter, reference_matches, word_errors};
use aria_stt::parakeet::{Device, Parakeet};
use clap::Parser;
use serde_json::json;

use crate::flag_path::expand;

const EXAMPLES: &str = "\
Examples:
  aria-bench dictate --manifest build/corpus-long/manifest.tsv --gpu --out long.jsonl
  aria-bench dictate --wav dictation.wav --pace realtime
";

#[derive(Parser)]
#[command(about = "Streaming dictation replayed through the pipeline", after_help = EXAMPLES)]
pub(crate) struct Cli {
    /// A manifest of recordings: one `path<TAB>reference` per line
    #[arg(long = "manifest")]
    manifests: Vec<String>,
    /// A recording with no reference text
    #[arg(long = "wav")]
    wavs: Vec<String>,
    /// Parakeet model directory
    #[arg(long, default_value = "~/.aria/models/parakeet/parakeet-tdt-0.6b-v3")]
    parakeet: String,
    /// Run Parakeet on the GPU
    #[arg(long)]
    gpu: bool,
    /// How the recording reaches the pipeline
    #[arg(long, value_enum, default_value_t = Pace::Lockstep)]
    pace: Pace,
    /// Where to write one JSON line per recording
    #[arg(long)]
    out: Option<String>,
}

pub(crate) fn run(cli: &Cli) -> anyhow::Result<()> {
    let recordings = recordings(cli)?;
    anyhow::ensure!(!recordings.is_empty(), "name a --manifest or a --wav");
    let device = if cli.gpu { Device::Gpu } else { Device::Cpu };
    let model =
        Arc::new(Parakeet::load(expand(&cli.parakeet)?, device).context("Parakeet did not load")?);
    // Only once the model loaded, so a retry finds no output left behind.
    let mut out = output(cli)?;
    let mut totals = Totals::default();
    for (wav, reference) in &recordings {
        let pressed =
            press(wav, &model, cli.pace).with_context(|| format!("pressing {}", wav.display()))?;
        let (typed, decodes) = (pressed.typed, pressed.decodes);
        let text: String = typed.iter().map(|(_, text)| text.as_str()).collect();
        let scored = reference.as_deref().map(|reference| {
            let errors = word_errors(reference, &text);
            let last_kept = reference_matches(reference, &text).last().copied();
            (errors, last_kept)
        });
        let row = json!({
            "wav": wav,
            "reference": reference,
            "typed": typed.iter().map(|(at, text)| json!([at.as_secs_f64(), text])).collect::<Vec<_>>(),
            "text": text,
            "words": aria_bench::stt::words(&text).len(),
            "substitutions": scored.map(|(errors, _)| errors.substitutions),
            "deletions": scored.map(|(errors, _)| errors.deletions),
            "insertions": scored.map(|(errors, _)| errors.insertions),
            "last_word_kept": scored.and_then(|(_, kept)| kept),
            "decodes": decodes.count,
            "empty_decodes": decodes.empty,
            "decoded_seconds": decodes.audio.as_secs_f64(),
        });
        totals.decodes.count += decodes.count;
        totals.decodes.empty += decodes.empty;
        totals.decodes.audio += decodes.audio;
        if let Some((errors, _)) = scored {
            totals.reference_words +=
                aria_bench::stt::words(reference.as_deref().unwrap_or("")).len();
            totals.substitutions += errors.substitutions;
            totals.deletions += errors.deletions;
            totals.insertions += errors.insertions;
        }
        println!("{row}");
        if let Some(out) = &mut out {
            out.write(&row)?;
        }
    }
    if let Some(out) = out {
        out.finish()?;
    }
    eprintln!(
        "decodes {}, empty {} ({:.1}%), mean window {:.2} s",
        totals.decodes.count,
        totals.decodes.empty,
        100.0 * totals.decodes.empty as f64 / totals.decodes.count.max(1) as f64,
        totals.decodes.audio.as_secs_f64() / totals.decodes.count.max(1) as f64
    );
    if totals.reference_words > 0 {
        let errors = totals.substitutions + totals.deletions + totals.insertions;
        eprintln!(
            "reference words {}, S/D/I {}/{}/{}, WER {:.2}%",
            totals.reference_words,
            totals.substitutions,
            totals.deletions,
            totals.insertions,
            100.0 * errors as f64 / totals.reference_words as f64
        );
    }
    Ok(())
}

#[derive(Default)]
struct Totals {
    reference_words: usize,
    substitutions: usize,
    deletions: usize,
    insertions: usize,
    decodes: DecodeTally,
}

/// The rows hold reference and typed text, which may be the user's own
/// speech: the file is new and private, never one that exists.
fn output(cli: &Cli) -> anyhow::Result<Option<RecordWriter>> {
    let Some(path) = &cli.out else {
        return Ok(None);
    };
    Ok(Some(RecordWriter::create(expand(path)?)?))
}

fn recordings(cli: &Cli) -> anyhow::Result<Vec<(PathBuf, Option<String>)>> {
    let mut recordings = Vec::new();
    for manifest in &cli.manifests {
        let corpus = Corpus::load(&expand(manifest)?)?;
        recordings.extend(corpus.utterances().iter().map(|utterance| {
            (
                utterance.audio().to_path_buf(),
                Some(utterance.reference().to_owned()),
            )
        }));
    }
    // A replay takes only an absolute path.
    for wav in &cli.wavs {
        recordings.push((std::path::absolute(expand(wav)?)?, None));
    }
    Ok(recordings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_of(contents: &str) -> (tempfile::TempDir, Cli) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("manifest.tsv");
        std::fs::write(&path, contents).unwrap();
        let cli = Cli::parse_from(["dictate", "--manifest", path.to_str().unwrap()]);
        (directory, cli)
    }

    #[test]
    fn a_manifest_is_held_to_the_corpus_rules() {
        for contents in ["relative.wav\tONE TWO THREE\n", "/corpus/one.wav\t \n", ""] {
            let (_directory, cli) = manifest_of(contents);

            assert!(recordings(&cli).is_err(), "{contents:?} is refused");
        }
    }

    #[test]
    fn a_relative_recording_is_found_from_the_working_directory() {
        let cli = Cli::parse_from(["dictate", "--wav", "dictation.wav"]);

        let recordings = recordings(&cli).unwrap();

        let expected = std::env::current_dir().unwrap().join("dictation.wav");
        assert_eq!(recordings, [(expected, None)]);
    }

    #[test]
    fn an_existing_output_is_refused_and_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("typed.jsonl");
        std::fs::write(&path, "kept").unwrap();
        let cli = Cli::parse_from(["dictate", "--out", path.to_str().unwrap()]);

        assert!(output(&cli).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "kept");
    }

    #[test]
    fn a_model_that_fails_to_load_leaves_no_output() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("typed.jsonl");
        let missing = directory.path().join("missing");
        let cli = Cli::parse_from([
            "dictate",
            "--wav",
            "dictation.wav",
            "--parakeet",
            missing.to_str().unwrap(),
            "--out",
            path.to_str().unwrap(),
        ]);

        assert!(run(&cli).is_err());
        assert!(!path.exists());
    }
}
