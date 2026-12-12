# Speech benchmarks

These recipes measure how well Aria's speech engines hear, and how fast they
respond. Run them from the repository root. They build in release mode.

## Quick start

```sh
just accuracy-check
```

The check runs Parakeet on LibriSpeech at the `model` and `pipeline` depths.
Without a baseline, it skips the comparison.

Open `candidate/` under the printed folder for your results.
If you supply a baseline, the check writes its scores to `base/`.

## The test audio

Run `target/release/aria-bench stt corpus build KIND` to create
`build/corpora/NAME` with a manifest that points to WAV files.

| Kind | Builds |
|---|---|
| `librispeech` | The pinned LibriSpeech test-clean recordings the accuracy check runs |
| `librispeech-pr` | The [14 pull request recordings](corpus/librispeech-pr.txt) from `librispeech` |
| `noisy --from NAME --snr DB` | A copy of corpus `NAME` under room noise, as `noisy-DBdb` |
| `short` | Every test-clean utterance of five words or fewer |
| `long` | Test-clean utterances joined into 90 to 115 s recordings, at most one per speaker |
| `pause` | As `long`, with 3 s of silence between utterances |

Use `--name NAME` to choose a name or `--out PATH` to choose a folder.
Only `librispeech` and `librispeech-pr` accept existing folders.
They share WAV files that match the [recording hashes](corpus/librispeech-test-clean.tsv)
and reject unrelated files.

The first build downloads the LibriSpeech archive to `build/corpus/librispeech`.
For `noisy`, install unzip to extract the
[DEMAND recordings](corpus/demand-noise.tsv) (CC BY-SA 3.0) into `build/noise`.

## Use an existing corpus

In `manifest.tsv`, put the absolute WAV path and spoken reference on each
line, separated by a tab. For written scoring, append two tab-separated
fields, the written reference and comma-separated tags. Leave the last
field empty if you have no tags.

The spoken score normalizes words. The written score counts word, case
and punctuation errors separately. End each written reference with a period,
question mark, exclamation point or ellipsis. Aria scores the last two as
periods. Omit commas between words.

## Word error rate

Run `just driver` to build the bench in `target/release` and the driver in
`build/drivers/HEAD`.

```sh
target/release/aria-bench stt run \
    --driver HEAD \
    --depth model,stream \
    --backend whisper,parakeet \
    --corpus librispeech,short
```

The bench prints word error rates and saves results under `build/bench/runs`.
It reuses valid readouts from `build/bench/cache`.

| Recipe | Measures |
|---|---|
| `just bench-smoke` | Streaming accuracy of Whisper, Parakeet and Nemotron on `librispeech` |
| `just bench-first-text` | Time to the first text |
| `just bench-latency` | Wait from the end of the recording until the text is copied, or typed with `ARIA_BENCH_STREAMING=1` |

## How CI gates accuracy

Pull requests run both depths on [14 recordings](corpus/librispeech-pr.txt)
from 14 speakers. This sample can miss small regressions. On main, CI runs
the sample and the full 100 recordings.

CI saves both baselines by commit, runner image and recording lists.
It compares each depth with the same recordings from the base commit,
using the current scorer for both runs. CI computes a paired 95% confidence
interval for the change in word error rate. The check fails if the upper
bound exceeds 0.5 percentage points or the result is inconclusive.
One extra error can make the small sample inconclusive.

On a cache miss, CI measures the base driver alongside the candidate.
If the commit predates the driver, CI warns and skips the comparison.

To run the pull request sample locally, leave the baseline and commit empty.

```sh
just accuracy-check "" "" pr
```

For the full check, pass the base run folder from a main `accuracy-check`
artifact. To compare with a pull request artifact, append `"" pr`.

```sh
just accuracy-check /absolute/path/to/base-run
```

To measure the base driver, pass a nonexistent folder and the commit.
The check saves that run under `measured/`.

```sh
just accuracy-check \
    /absolute/path/to/new-folder \
    COMMIT
```

## Comparing two saved runs

Use the matching bench version to read older files. To regenerate a
baseline, rerun the same jobs with the base commit's driver.

```sh
target/release/aria-bench stt compare RUN_FOLDER OTHER_RUN_FOLDER
target/release/aria-bench stt check /absolute/path/candidate.jsonl \
    --baseline /absolute/path/baseline.jsonl \
    --max-wer-increase 0
```

`stt compare` shows runs side by side without loading a model.
`stt check` requires the upper bound of the 95% confidence interval for
the increase in word error rate to stay within `--max-wer-increase`.
Use `0.001` for 0.1 percentage points. Failed recordings or too few pairs
prevent a pass.

## Latency

Latency varies by machine, so none is committed. Compare two runs from the
same machine, back to back, with nothing else heavy running. Fix the run
count first. Rerunning until a comparison passes proves nothing.

`just bench-latency` gates the daemon's wait after the recording ends
(`release->delivered`) and the client's `capture->delivered`; with
streaming, also the first and last text the target app received. The
client series include the fixture's playback, so a nonzero margin is loose
on them. A verdict needs at least 6 runs per side; with fewer it reads
inconclusive, which fails.

`ARIA_BENCH_BASELINE` names a saved latency JSON to compare against.
`ARIA_BENCH_MAX_REGRESSION` allows a slowdown, as a fraction of the
baseline's median. It defaults to 0, which an unchanged build fails: two
runs of one build differ by noise, so the comparison reads inconclusive.
Compare a build against itself first, then set the margin above that
spread. To recompare saved runs without the daemon:

```sh
just bench-latency-compare \
    /absolute/path/baseline.json \
    /absolute/path/candidate.json \
    0.1
```

Here `0.1` allows a 10% slower median.
