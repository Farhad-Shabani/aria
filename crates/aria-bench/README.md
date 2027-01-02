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
If the artifact lacks `short/`, complete `dictation/` files, or `long/` (for `both` or `long`), compare with the base commit instead.

Open `candidate/` in the printed run folder for LibriSpeech scores.
The `short/` subfolder holds scores for phrases with and without a noisy lead-in.
The `long/` subfolder holds scores for long and pause recordings.
Find written scores in `dictation/` and `prose/`.
Find baseline scores in `base/`. For a Git commit, `measured/` holds the base run.

## What fails the accuracy check

CI checks each depth separately. Pull requests use [`librispeech-small`](corpus/librispeech-small.txt).
On `main`, CI also checks the full list.

| Recordings | Depths | Failure |
|---|---|---|
| LibriSpeech sample and full list | `model`, `pipeline` | The upper bound of the paired 95% confidence interval for the word error rate (WER) increase exceeds 0.5 percentage points. |
| [Short phrases](corpus/librispeech-short.tsv) with and without a noisy lead-in | `pipeline` | CI applies the LibriSpeech WER limit separately to each set. |
| [Dictation](corpus/dictation/dictation.tsv) | `pipeline`, `vocabulary`, `cleaned` (`streaming` and `complete`) | More word, sentence ending or capitalization errors, or fewer exact name matches. |
| [Long](corpus/librispeech-long.tsv) and [pause](corpus/librispeech-pause.tsv) | `pipeline` | CI applies the LibriSpeech WER limit separately to each set on `main`. |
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
| `long` | Long and pause recordings | `main` |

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

For Persian, [prepare a corpus](#use-an-existing-corpus) of Persian recordings and references in `build/corpora/fa`.
With the TinyASR model installed, run:

```sh
target/release/aria-bench stt run \
    --driver HEAD \
    --depth model,stream \
    --backend tinyasr \
    --corpus fa \
    --language fa
```

For spoken WER, `stt run` treats Arabic and Persian letter variants alike and matches numbers such as `بیست و پنج` and `۲۵`.
It also matches one word with two adjacent words that spell it together.
Written scoring keeps these distinctions.

For pipeline depths, `--application com.apple.Notes` selects Notes formatting.

For models that stream by agreement, add `--agreement 200x3` to `stt run` or `latency run`.
`200x3` requests a prediction every 200 ms. The bench waits for three matching predictions.
For `stt run`, use `--depth stream` or a pipeline depth with streaming delivery.
For `latency run`, use `--runner pipeline` with streaming delivery. Both drivers use the same setting.
Find the requested setting in the build label. Pipeline tables show how often the bench feeds audio.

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
Use `0.001` for 0.1 percentage points. Candidate recording failures or too few healthy pairs prevent a pass. When the candidate fixes baseline-only failures, `stt check` excludes those recordings from the paired comparison.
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

The scorer normalizes spoken words. End each written reference with `.`, `?`, `؟`, `!` or `…`.
The scorer treats `!` and `…` as periods. Omit commas between words.
Keep meaningful symbols, such as the slash in `/docs` or the minus sign in `-15`.

## Word latency

On macOS, compare the delay between each spoken word’s end and its delivery.
The default run times insertions in memory. Use a field run to measure when an app receives each word.

1. Install [Montreal Forced Aligner](https://montreal-forced-aligner.readthedocs.io/) and its `english_us_arpa` dictionary and acoustic model.
2. Build the HEAD driver with `just driver`. Both drivers need `latency-bench`.
3. In the baseline checkout, build its driver:

   ```sh
   bash crates/aria-bench/scripts/build-driver.sh --features aria-bench-driver/latency-bench
   ```

4. Back in the candidate checkout, align the [LibriSpeech corpus](#build-a-corpus).

   ```sh
   target/release/aria-bench latency align --corpus librispeech
   ```

   The aligner skips existing files. After editing a reference, delete its `alignments/ID.json` and rerun this step.
   If the written reference is missing or doesn't match the speech, the bench matches spoken words without regard to case.

5. Replace `BASE` with the baseline executable path and `RUN_DIR` with a new directory.

   ```sh
   target/release/aria-bench latency run \
       --corpus librispeech \
       --baseline BASE \
       --candidate HEAD \
       --backend parakeet \
       --depth pipeline \
       --delivery streaming \
       --out RUN_DIR
   ```

   Expect `overall: measured` and exit code 3. Memory runs never give a verdict.

### Get a verdict

**Field runs take keyboard focus and type into the focused app.**
Use an idle desktop. Enable Accessibility for your terminal in System Settings > Privacy & Security.
Any command in that terminal can then post keystrokes. Turn the permission off after the run.

**`--retain-text` saves trial transcripts in the run directory.**
Without it, the bench tries to delete timelines and field files after scoring, failure or cancellation.
You cannot rescore a run that discarded its text.

1. Compare a build against itself to choose how much variation to allow.
2. Rerun with `--output field`, `--allow-typing` and `--retain-text` in a fresh directory. Keep at least 10 repeats per entry.
3. Rescore the field run. Replace `RUN_DIR` and the example margins with your own.

   ```sh
   target/release/aria-bench latency compare \
       --run RUN_DIR \
       --margin-word-p50-ms 10 \
       --margin-word-p90-ms 20 \
       --margin-finish-p50-ms 20 \
       --margin-landed-points 1 \
       --margin-spoken-errors-points 0.5
   ```

You can also pass the margins directly to `latency run`.
Complete delivery needs no word latency margins. If any required margin is missing, the bench reports `measured`.
Rescoring requires the original corpus, alignments and compatible scoring rules.

### Choose a runner and output

**Clipboard runs overwrite the system clipboard.**
Use `--output clipboard` with `--allow-clipboard` and `--delivery complete`.
The bench clears the clipboard after checking the copy. Clipboard runs time the copy and never give a verdict.

The default runner uses the dictation pipeline. For `--runner daemon`, use `--depth pipeline`, `--model`, a `--device` other than `auto` and field or clipboard output.
The benchmark daemon disables history and project vocabulary.
With `--runner daemon --own-voice-only`, supply `--speaker-model`, `--segmentation-model` and `--profiles-dir` with an enrolled owner.
Short turns can pass without speaker identification.

### Read the result

Positive `harm` means the candidate did worse. Harm uses milliseconds for latency and percentage points for rates.
`lost` means only the baseline reached that percentile.
A pass requires valid trials and matching settings across both builds.
Check `reasons` and `invalid_reasons` in `report.json` if a comparison is inconclusive.

`--depth cleaned` requires a written reference for every entry.
With written references, the candidate fails if it makes more word, sentence-ending or case errors.
With vocabulary files, fewer name matches also fail it.

| Exit code | Meaning |
|---|---|
| 0 | Pass |
| 1 | Fail or inconclusive |
| 2 | Usage error or refused input |
| 3 | Measured only, with no verdict |
| 130 | Interrupted |

Stage timings and diagnostics do not affect the verdict. Words without stage timings still count toward total latency.
For custom alignments, see the [alignment format](src/latency/alignment.rs).
