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

## Word latency

`aria-bench latency` times each spoken word from the moment it ends in the recording until it is delivered. It compares a baseline and a candidate driver on the same paced replay.
By default the driver records when each insertion call starts. With `--output field`, the bench opens a test window and times when its text field receives each word.

**A field run types into the focused app and takes keyboard focus.** Run it on an idle desktop and add `--allow-typing`. A trial that loses focus counts as invalid.

**Field delivery needs Accessibility permission, and macOS grants it to the terminal app that runs `aria-bench`, not to the driver.** While it holds the permission, every command you run in that terminal can post keystrokes to other apps. Turn it on for that terminal in System Settings > Privacy & Security > Accessibility, and turn it off again after the run.

With `--output clipboard`, each trial copies its whole text to the general pasteboard, as Aria's copy output does, so it needs `--delivery complete`. **A clipboard run replaces the system clipboard,** so add `--allow-clipboard`. After each trial the bench reads the pasteboard's plain text, checks it against what the driver copied, then clears it. The driver times each copy from the pasteboard write to its return, which is no app receiving the text, so a clipboard run only measures. It needs no Accessibility permission.

Before you start, install [Montreal Forced Aligner](https://montreal-forced-aligner.readthedocs.io/) and download its `english_us_arpa` dictionary and acoustic model. The bench reads word ends from the aligner, never from the recognizer it measures.

1. Time the corpus's words. This writes `alignments/ID.json` beside the manifest and skips entries that already have one.

   ```sh
   target/release/aria-bench latency align --corpus librispeech
   ```

   For an entry with a written reference, the alignment takes each word's written form from it, so the bench expects `25` where the speaker said "twenty five", and `aria-kit` for "aria dash kit". When the reference doesn't fit the spoken words, as when cleanup drops a filler or a repeated word, that entry keeps its spoken forms, and `latency align` names it and the word that didn't fit.

   If you edit an entry's written reference later, `latency run` refuses the alignment made from the old one. Delete `alignments/ID.json` and run `latency align` again.

2. Build both drivers into `build/drivers/`. Latency jobs need the driver's `latency-bench` feature, which `just driver` turns on for HEAD. A driver built without it refuses a latency job before the bench opens the field. For a base revision whose driver declares the feature, run that revision's `crates/aria-bench/scripts/build-driver.sh --features aria-bench-driver/latency-bench`.
3. Run both drivers in alternating A, B, B, A blocks. Each block replays every entry once, after one warm-up press. Add `--retain-text` to compare the run again later.

   ```sh
   target/release/aria-bench latency run \
       --corpus librispeech \
       --baseline BASE \
       --candidate HEAD \
       --backend parakeet \
       --depth pipeline \
       --delivery streaming \
       --retain-text \
       --out /absolute/path/to/run
   ```

   You should see a table of the checks, then `overall: measured`. The run took no margins, so it only measures.
4. Compare the run again with a margin for every required check. Choose the margins in advance from a build compared with itself.

   ```sh
   target/release/aria-bench latency compare \
       --run /absolute/path/to/run \
       --margin-word-p50-ms 10 \
       --margin-word-p90-ms 20 \
       --margin-finish-p50-ms 20 \
       --margin-landed-points 1 \
       --margin-spoken-errors-points 0.5
   ```

`latency run` takes the same margin flags as `latency compare`.

### Runners

By default each block runs the dictation pipeline the driver builds itself. With `--runner daemon`, each block's driver hosts the real daemon in its own process and sends every press to it as a Start over the daemon's socket. The replay, marks and delivery records stay the same, so both runners' timelines score alike.

A daemon block runs in its own sandbox home inside the run folder, `block-NN-SIDE.home`, which holds the settings the driver writes for it. The bench deletes the sandboxes with the trial text. History and project vocabulary stay off, so a sandbox holds no dictated text, and **a daemon run doesn't time the history sink**. A daemon block runs only at the pipeline depth, so `latency run` refuses `--depth vocabulary` and `--depth cleaned` with `--runner daemon` before it opens the field. A daemon block needs `--model` and a `--device` other than `auto`, since its sandbox holds no model and the daemon picks a device by its own rule. It delivers through the platform, so it has no memory output.

With `--runner daemon`, `--own-voice-only` makes each block's daemon pass only the owner's voice, as **Only type my voice** does. Name the models and enrolled voices with `--speaker-model`, `--segmentation-model` and `--profiles-dir`, as the `[speaker]` settings name them. Before it starts the daemon, the driver refuses a profiles folder that holds no owner the speaker model can compare against, or a profile it can't read.

Every press records which words it let out. A press that let out everyone's words in an own-voice run, or only the owner's in any other run, fails the product check. An own-voice trial without that record is invalid.

### Verdicts

Every comparison needs `--margin-finish-p50-ms`, `--margin-landed-points` and `--margin-spoken-errors-points`. Streaming delivery also needs `--margin-word-p50-ms` and `--margin-word-p90-ms`. Complete delivery gates on finish p50, not on word percentiles. Without every required margin, the comparison only measures. It reports each check without a verdict and ends `measured`.

Every check also shows its `harm`, with or without margins. Harm is how much worse the candidate is, in milliseconds for a latency and percentage points otherwise. A positive harm means the candidate is worse. Beside it, the table shows the 95% range the bench finds by resampling the corpus's entries. Written checks have no range. A margin judges these same numbers. `lost` means the candidate never reached a percentile that the baseline reached.

A memory or clipboard run never gates. It times insertion or copy calls, not field receipt, so it only measures whatever margins you give. Neither does a run with fewer than 10 `--repeats`, too few to judge. The table and `report.json` say why a run only measured.

A pass needs every scheduled trial valid in both builds. A trial whose replay chunk left more than `--max-late-ms` late counts as invalid. Every block of both builds must also report the same build profile, runner, model content, device, language, writing, streaming strategy and stride. An own-voice run also needs the same speaker model, segmentation model and enrolled voices. Otherwise the identity check is inconclusive, and so is the comparison.

When the schedule, identity, product or leakage check doesn't pass, the table adds a line that says why, such as `identity: blocks differ in device`. `report.json` lists the same lines under `reasons`. A block that never ran records no driver settings, so it also makes the identity check inconclusive.

The `invalid trials` line counts each build's invalid trials by reason. `report.json` writes the same counts as `invalid_reasons`.

| Reason | Why the bench distrusts the trial |
|---|---|
| `unrun` | An earlier field block stopped, so this trial's block never ran |
| `field untrusted` | The field lost keyboard focus or failed, so its block stopped on this trial or an earlier one |
| `driver refused` | The driver refused the job before it recorded the trial |
| `barrier broken` | The driver broke the barrier before it recorded the trial |
| `unrecorded` | The driver never recorded the trial |
| `field sealed nothing` | The field sealed nothing of the trial |
| `audio rejected` | The driver rejected the trial's audio |
| `admission unrecorded` | An own-voice trial has no record of which words its press let out |
| `capture never ready` | Capture never got ready |
| `replay late` | A replay chunk left more than `--max-late-ms` late |
| `padding mismatch` | The trial's leading silence isn't the schedule's |
| `edits unreplayable` | The trial's edits don't replay into its final text |

Before it creates the run folder, `latency run` refuses settings that make a job no driver accepts. One example is a `--chunk-samples` value as long as the 10 s that capture waits for audio.

When corpus entries have a written reference, the bench scores each trial's final text against it. It checks written words, sentence-ending marks and case. With vocabulary files, it also counts the expected names the text holds. These checks take no margin. Any increase in written word, mark or case errors fails the candidate. So does any drop in name hits. At other depths, a corpus without written references skips them.

**`--depth cleaned` needs a written reference for every entry.** Cleanup changes the written text, so spoken checks alone can't judge it. `latency run` names the entries without one and refuses to start. `latency compare` only measures a cleaned run whose corpus lacks them.

| Exit code | Meaning |
|---|---|
| 0 | Pass |
| 1 | Fail or inconclusive |
| 2 | Usage error or refused input |
| 3 | Measured only, with no verdict |
| 130 | Interrupted |

### Trial text

**The timelines and field files hold what each trial typed.** Without `--retain-text`, `latency run` first records in its `run.json` that the run can't be scored again, then deletes them. It also deletes them when scoring or a block fails, or the run is cancelled. If the deletion fails, `latency run` reports it and exits 1. `latency compare` refuses such a run. It names the run's `report.json`, or says that scoring failed and the run has no report.

`run.json` and `report.json` record the bench's `scoring` version, which changes whenever its rules for matching, scoring or gating change. `latency compare` reads only the `run.json` version this bench writes, and only a run scored under its `scoring` version. To compare an older run, use the bench version that wrote it.

### Report

The table's `receipts matched` line and the `comparisons` list in `report.json` name how the bench matched the field's words against the alignments. `exact` matches the written form, case and symbols included. `case-folded` ignores case. `latency align` writes exact alignments from written references. An entry without a written reference, or whose reference doesn't fit its spoken words, gets spoken forms that match case-folded, a weaker check.

Below the checks, the table and `report.json` split each landed word's latency into stages: replay, capture transfer, recognition, handoff, gate, pipeline wait, correction, deferred, ready, dispatch and landing. Each stage shows p50 and p90 over the split and merged words of each build. No verdict reads them. The bench times stages from the marks the driver records. A word whose marks are lost, missing or out of order counts as unsplit and keeps its latency. A word written from source words the bench can't tell apart counts as merged and takes their latest times.

Complete delivery types each utterance as one piece that names no source word, and its words pass no gate. Its table and `report.json` show the stages as not applicable.

A timeline in another schema than the bench reads fails the run.

The `diagnostics` object in `report.json` holds more readings that no verdict reads. The p50 readings cover only the trials both builds scored, as the checks do, and leave out a trial whose timeline lacks one of the reading's instants, such as a release. Below the stages, the table shows where each trial spent its time before capture was ready, then the five readings from `press_to_first_text_p50` to `ready_to_first_finalized_p50`, then the pipeline's own phase timings.

A daemon run splits the time before capture into four spans: request, from the press to the daemon decoding its Start; queue, from there to the press's job running; claim, from there to the microphone claim; and startup, from the claim to capture ready. A pipeline run has no daemon before its press, so the table shows request, queue and claim as `n/a`, and `report.json` writes `"daemon": "not_applicable"`.

| Reading | What it holds |
|---|---|
| `warm_ups` | How each block's warm-up ended, in schedule order |
| `first_word_p50` | p50 latency of each trial's first counted word |
| `final_edit_p50` | p50 time from the end of intended speech to each trial's last edit |
| `startup_p50` | p50 time to capture ready: from the microphone claim in a daemon run, from the press for `--origin press` in a pipeline run |
| `daemon` | In a daemon run, `split` with `request_p50`, `queue_p50` and `claim_p50`; `request_p50` needs `--origin press`. `not_applicable` in a pipeline run. |
| `press_to_first_text_p50` | p50 time from the press to each trial's first edit, for `--origin press` |
| `press_to_last_text_p50` | p50 time from the press to each trial's last edit, for `--origin press` |
| `press_to_return_p50` | p50 time from the press to the driver's call returning: the daemon's reply to its Start, or the pipeline's return. For `--origin press`. |
| `release_to_last_text_p50` | p50 time from the release to each trial's last edit |
| `ready_to_first_finalized_p50` | p50 time from capture ready to each trial's first finalized text |
| `phases` | p50 of what the pipeline timed of each press itself, as its log reports it: `recording_p50`, `transcription_p50` and `delivery_p50`, `execution_p50` for the whole press, and `after_recording_p50` from the recording's end to the end of the last timed phase. Streaming times no delivery phase, and only a daemon run times the whole press. |
| `pairs` | How many trials both builds scored |
| `negative_latencies` | Words received before their spoken end |
| `ambiguous` | Counted word groups whose receipt is ambiguous |
| `unrun` | Trials of field blocks that never ran because an earlier field block stopped, for each build. `invalid` counts them too. |
| `invalid_percent` | Invalid trials per hundred scheduled, for each build |
| `invalid_difference_points` | The candidate's invalid percentage less the baseline's |

An alignment file can also come from another aligner or a hand-labelled audit. Its format is described at the top of `src/latency/alignment.rs`.
