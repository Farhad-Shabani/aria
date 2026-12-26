//! The `own-voice-corpus` subcommand: dictation-shaped conversations read by
//! LibriSpeech speakers, one enrolled owner each, for replaying through the
//! own-voice filter.

use std::num::NonZeroUsize;

use anyhow::Context;
use aria_bench::interrupt::Interrupt;
use aria_bench::librispeech::Subset;
use aria_bench::own_voice::scores::{self, measure};
use aria_bench::own_voice::{Request, write_corpus};
use clap::Parser;

use crate::flag_path::{LIBRISPEECH, expand};

const EXAMPLES: &str = "\
Examples:
  aria-bench own-voice-corpus --out build/own-voice
";

#[derive(Parser)]
#[command(
    about = "Conversations for the own-voice filter, read by LibriSpeech speakers",
    after_help = EXAMPLES
)]
pub(crate) struct Cli {
    /// LibriSpeech cache; test-clean is downloaded here when missing
    #[arg(long, default_value = LIBRISPEECH)]
    librispeech: String,
    /// wespeaker speaker-embedding ONNX model
    #[arg(long, default_value = "~/.aria/models/wespeaker/en/model.onnx")]
    speaker_model: String,
    /// Empty directory to write one folder per owner and `voices.json` into
    #[arg(long)]
    out: String,
    /// How many speakers take a turn as the owner, alternating female and male
    #[arg(long, default_value = "4")]
    owners: NonZeroUsize,
    /// Include soft-owner, short-other, and background-voice stress scenarios
    #[arg(long)]
    stress: bool,
}

pub(crate) fn run(cli: &Cli) -> anyhow::Result<()> {
    let out = expand(&cli.out)?;
    std::fs::create_dir_all(&out).context("creating the corpus directory")?;
    let request = Request {
        librispeech: expand(&cli.librispeech)?,
        speaker_model: expand(&cli.speaker_model)?,
        owners: cli.owners.get(),
        stress: cli.stress,
    };
    let interrupt = Interrupt::arm().context("failed to catch Ctrl-C")?;
    let owners = write_corpus(&request, &out, &interrupt.token())?;
    let owners: Vec<String> = owners.iter().map(u32::to_string).collect();
    println!("wrote owners {} to {}", owners.join(", "), out.display());
    Ok(())
}

#[derive(Parser)]
#[command(
    about = "How far apart an owner's voice and others score, by window length",
    after_help = "Examples:\n  aria-bench own-voice-scores --out build/own-voice-scores-dev.json\n  aria-bench own-voice-scores --subset test-clean --out build/own-voice-scores-test.json\n"
)]
pub(crate) struct ScoresCli {
    /// Subsets whose speakers are enrolled and heard
    #[arg(long = "subset", value_enum, default_values_t = [Subset::DevClean, Subset::DevOther])]
    subsets: Vec<Subset>,
    /// LibriSpeech cache; each subset is downloaded here when missing
    #[arg(long, default_value = LIBRISPEECH)]
    librispeech: String,
    /// wespeaker speaker-embedding ONNX model
    #[arg(long, default_value = "~/.aria/models/wespeaker/en/model.onnx")]
    speaker_model: String,
    /// The summary JSON
    #[arg(long)]
    out: String,
}

pub(crate) fn run_scores(cli: &ScoresCli) -> anyhow::Result<()> {
    let librispeech = expand(&cli.librispeech)?;
    std::fs::create_dir_all(&librispeech).context("creating the LibriSpeech cache")?;
    let request = scores::Request {
        librispeech,
        subsets: cli.subsets.clone(),
        speaker_model: expand(&cli.speaker_model)?,
        out: expand(&cli.out)?,
    };
    let interrupt = Interrupt::arm().context("failed to catch Ctrl-C")?;
    measure(&request, &interrupt.token())?;
    Ok(())
}
