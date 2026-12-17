# Speech benchmarks

Run these commands from the repository root. The recipes build in release mode.

## Quick start

```sh
just accuracy-check
```

Without a baseline, the bench reports Parakeet scores for LibriSpeech and dictation.
Only prose requires an exact match (`Read and/or write.`). The driver applies Notes formatting without opening the app.

| Goal | Command |
|---|---|
| Run the small sample | `just accuracy-check "" "" small` |
| Compare with a Git commit | `just accuracy-check "" COMMIT` |
| Compare with a saved run from `main` | `just accuracy-check /absolute/path/to/base-run` |
| Compare with a saved pull request run | `just accuracy-check /absolute/path/to/base-run "" small` |

For saved runs, use the folder from the `accuracy-check` artifact.
CI measures it on Linux x64, so on another platform compare with the base commit instead.
If the artifact lacks `short/`, compare with the base commit instead.

Open `candidate/` in the printed run folder for LibriSpeech scores.
The `short/` subfolder holds scores for phrases with and without a noisy lead-in.
Find written scores in `dictation/` and `prose/`.
Find baseline scores in `base/`. For a Git commit, `measured/` holds the base run.

## What fails the accuracy check

CI checks each depth separately. Pull requests use [`librispeech-small`](corpus/librispeech-small.txt).
On `main`, CI also checks the full list.

| Recordings | Depths | Failure |
|---|---|---|
| LibriSpeech sample and full list | `model`, `pipeline` | The upper bound of the paired 95% confidence interval for the word error rate (WER) increase exceeds 0.5 percentage points. |
| [Short phrases](corpus/librispeech-short.tsv) with and without a noisy lead-in | `pipeline` | CI applies the LibriSpeech WER limit separately to each set. |
| [Dictation](corpus/dictation/dictation.tsv) | `pipeline`, `vocabulary`, `cleaned` | More word, sentence ending or capitalization errors, or fewer exact name matches. |
| [Prose](corpus/dictation/prose.tsv) | `pipeline` | The Notes transcript differs from the expected text. |

Inconclusive comparisons fail. One extra word error can make the small sample inconclusive.
CI compares totals for each written metric. Removing a repeated word can improve the text while raising spoken WER.

CI skips the accuracy benchmark when the [speech inputs](scripts/accuracy-inputs.sh) match the base commit.
Include new dependencies that affect accuracy in that list.

CI measures the recordings in groups.

| Group | Recordings | Runs on |
|---|---|---|
| `sample` | LibriSpeech sample, short phrases, dictation and prose | Pull requests and `main` |
| `lead3s` | Short phrases with a noisy lead-in | Pull requests and `main` |
| `librispeech` | LibriSpeech full list | `main` |

A pull request measures its groups one after another on one runner.
On `main`, each group runs on its own runner, in parallel with the others.

CI reuses a group's baseline from `main` or the same pull request when the inputs, runner image and corpus match.
Otherwise, one Linux runner measures the base and then the candidate.
CI skips prose when it measures the base.
The same scorer evaluates both runs.
If the base predates the driver, CI warns and skips the comparison.

## Measure WER

Run `just bench-smoke` for streaming WER on LibriSpeech with Whisper, Parakeet and Nemotron.
`just driver` builds the bench in `target/release` and the driver in `build/drivers/HEAD`.
This example uses the [LibriSpeech corpus](#build-a-corpus) from the accuracy check.

```sh
target/release/aria-bench stt run \
    --driver HEAD \
    --depth model,stream \
    --backend whisper,parakeet \
    --corpus librispeech
```

The bench saves results in `build/bench/runs` and reuses valid readouts from `build/bench/cache`.
RTFx equals audio duration divided by processing time, excluding startup.
At 0.5 RTFx, processing takes twice the audio duration.

For pipeline depths, `--application com.apple.Notes` selects Notes formatting.

## Compare saved runs

Use the matching bench version for older files.
To regenerate a baseline, rerun the same jobs with the base commit's driver.

```sh
target/release/aria-bench stt compare RUN_FOLDER OTHER_RUN_FOLDER
target/release/aria-bench stt check /absolute/path/candidate.jsonl \
    --baseline /absolute/path/baseline.jsonl \
    --max-wer-increase 0
```

`stt compare` shows runs side by side without loading a model.
For one driver and backend, `stt compare --markdown RUN_FOLDER` separates scores from timings.

`stt check` applies `--max-wer-increase` to the upper confidence bound.
Use `0.001` for 0.1 percentage points. Failed recordings or too few pairs prevent a pass.
For written accuracy, replace `--max-wer-increase 0` with `--check-written`.
Every recording needs a written reference.

## Build a corpus

`target/release/aria-bench stt corpus build KIND` creates a WAV manifest in `build/corpora/NAME`.
Use `--name NAME` to change the name or `--out PATH` to choose a folder.

| Kind | Recordings |
|---|---|
| `librispeech` | The [full test-clean list](corpus/librispeech-test-clean.tsv) for accuracy checks |
| `librispeech-small` | A sample from `librispeech` and [short phrases](corpus/librispeech-short.tsv) |
| `prose` | A spoken slash for Notes formatting |
| `dictation` | Short clips with spoken and written references, a dictionary and a sample project |
| `short` | Every test-clean utterance of five words or fewer |
| `lead3s --from NAME` | Each recording from `NAME` preceded by three seconds of Gaussian noise |
| `long` | Test-clean utterances joined into 90 to 115 s recordings, at most one per speaker |
| `pause` | Like `long`, with 3 s of silence between utterances |
| `noisy --from NAME --snr DB` | A copy of `NAME` with room noise, named `noisy-DBdb` |

The first LibriSpeech build downloads the archive to `build/corpus/librispeech`.
The `librispeech`, `librispeech-small` and `short` builders check recording hashes and reject unrelated files before reusing a folder.
`librispeech-small` reuses WAVs from `librispeech` for recordings on both lists.

CI builds `lead3s` from `short`. The builder generates noise in manifest order with a [fixed seed](src/speech/corpus/builders/noise.rs).
The builder scales the noise by the root mean square amplitude of each recording's first 100 ms.
Very quiet openings can produce a silent lead-in after 16-bit rounding.

The human dictation clips share one speaker from [Streaming Dictation ASR](../../THIRD-PARTY-NOTICES.md#streaming-dictation-asr).
The synthetic clips use eSpeak NG (US English) to isolate specific corrections.

For `noisy`, install unzip to extract the [DEMAND recordings](corpus/demand-noise.tsv) (CC BY-SA 3.0) into `build/noise`.

## Use an existing corpus

Use one line per recording in `manifest.tsv`. Separate the absolute WAV path and spoken reference with a tab.
For written scoring, append two tab-separated fields for the written reference and comma-separated tags.
Leave the last field empty if you have no tags.

The scorer normalizes spoken words. End each written reference with `.`, `?`, `!` or `…`.
The scorer treats `!` and `…` as periods. Omit commas between words.
Keep meaningful symbols, such as the slash in `/docs` or the minus sign in `-15`.

## Latency

| Recipe | Measures |
|---|---|
| `just bench-first-text` | Time to the first text |
| `just bench-latency` | Time from the end of the recording until Aria copies the text or types it with `ARIA_BENCH_STREAMING=1` |

Compare runs back to back on the same idle machine. Choose the run count in advance.
Fewer than six runs per side make the comparison inconclusive, which fails.

`just bench-latency` checks the daemon's `release->delivered` and the client's `capture->delivered`.
Streaming also checks when the target app receives the first and last text.
Client timings include playback, so a percentage margin allows more delay.

Set `ARIA_BENCH_BASELINE` to a saved latency JSON file.
`ARIA_BENCH_MAX_REGRESSION` sets the allowed slowdown as a fraction of the baseline median.
The default of zero can fail on timing noise. Compare a build against itself to choose a margin above that noise.

To compare saved runs without the daemon, use `0.1` to allow a 10% slower median.

```sh
just bench-latency-compare \
    /absolute/path/baseline.json \
    /absolute/path/candidate.json \
    0.1
```
