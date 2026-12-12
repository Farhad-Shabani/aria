mod diarize;
mod flag_path;
mod own_voice;
mod stt;
mod tts;

use std::process::ExitCode;

use clap::Parser;

#[derive(Parser)]
#[command(name = "aria-bench", about = "Benchmarks per model family")]
enum Cli {
    /// Speech to text: transcribe with drivers, score, compare, and build
    /// corpora.
    #[command(subcommand)]
    Stt(stt::Command),
    /// Latency and round-trip word error rate per TTS backend.
    Tts(tts::Cli),
    /// Speaker-label accuracy on synthesized conversations.
    Diarize(diarize::Cli),
    /// Conversations for the own-voice filter, with an enrolled owner.
    OwnVoiceCorpus(own_voice::Cli),
    /// How far apart an owner's voice and others score, by window length.
    OwnVoiceScores(own_voice::ScoresCli),
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,aria_bench=info")),
        )
        .init();
    aria_stt::whisper::install_logging_hooks();
    match Cli::parse() {
        Cli::Stt(command) => stt::run(&command),
        Cli::Tts(cli) => finish(tts::run(&cli)),
        Cli::Diarize(cli) => finish(diarize::run(&cli)),
        Cli::OwnVoiceCorpus(cli) => finish(own_voice::run(&cli)),
        Cli::OwnVoiceScores(cli) => finish(own_voice::run_scores(&cli)),
    }
}

fn finish(finished: anyhow::Result<()>) -> ExitCode {
    match finished {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            print_error(&error);
            ExitCode::FAILURE
        }
    }
}

fn print_error(error: &anyhow::Error) {
    eprintln!("Error: {error:?}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stt_takes_subcommands_and_no_flags_of_its_own() {
        let run = Cli::try_parse_from([
            "aria-bench",
            "stt",
            "run",
            "--driver",
            "HEAD",
            "--depth",
            "model",
            "--corpus",
            "short",
        ]);
        let flat = Cli::try_parse_from(["aria-bench", "stt", "--corpus", "manifest.tsv"]);

        assert!(matches!(run, Ok(Cli::Stt(stt::Command::Run(_)))));
        assert!(flat.is_err());
    }

    #[test]
    fn stt_given_nothing_prints_help_rather_than_reaching_main() {
        let Err(bare) = Cli::try_parse_from(["aria-bench", "stt"]) else {
            panic!("a bare stt names no subcommand");
        };

        assert_eq!(
            bare.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }
}
