# Vocabulary evaluation

Use text replay to check what dictation writes with your dictionary and project
vocabulary. You can replay the built-in cases without a model or an API key.
Run the commands from the repository root.

## Run the fixtures

Choose a fresh output path. The report contains transcripts and vocabulary.

```sh
cargo run \
  --release \
  --locked \
  -p aria-bench \
  --example vocabulary \
  -- fixtures fixtures.json
```

Open `fixtures.json` and find `dash_name`. With project vocabulary, “look in
aria dash stt” becomes `look in aria-stt`. The report has file mode `0600`.

To compare personal dictionary cases against a saved memory evaluation, append
the report path after `fixtures.json`. Replay checks every case's input,
expected text, terms and learned pairs before using its saved output.
Otherwise the baseline is the uncorrected input.

The fixtures check specific behavior. To measure accuracy on real speech, use
recordings you kept separate from development.

## Replay your recordings

Use `evaluate SUITE OUTPUT` after `--`. Follow the JSON format in
`crates/aria-bench/src/vocabulary-cases.json` for `SUITE`.

Keep each dataset's published split. Give overlapping clips and repetitions
from the same source the same `group`. If you take vocabulary from reference
transcripts, disclose that the matcher had access to the answers.

- Record `whole_input` and finalized `segments` separately. Set a missing
  observation to `null`. Joining segments can't reproduce whole-recording
  recognition.
- For streaming, you can supply one `sentence_ended_before` value per segment.
  Use `true` for a sentence break, `false` for a continuation and `null` for
  unknown.
- Mark each target in both references. `written_words` counts exact tokens
  separated by whitespace. `spoken_words` counts normalized spoken words.
  Start at zero, exclude the end index and keep ranges in order without overlap.

## Read the results

Compare `personal` with `project` to see what adding project terms changes.
Both use dictation's rules for spoken numbers and symbols. For example, the
spoken reference can contain “twelve boxes” while the written reference expects
`12 boxes`. A learned pair applies only while its written form appears in
`personal_terms`.

Streaming replay treats consecutive segments as uninterrupted speech.
`output_segments` shows each release, including a closing mark held until the
end. `output` shows the text with insertion spacing. The streaming baseline
joins the original segments, or saved legacy segments, with spaces.

| Report field | What it measures |
|---|---|
| `canonical_target_recall`, `overall_recovery` | Share of written targets spelled exactly, and share of baseline target errors corrected. Target tokens must match consecutively, including punctuation. |
| `introduced_errors`, `introduced_error_cases` | New error occurrences at aligned reference positions, and cases with any such error. |
| `introduced_incorrect_vocabulary_spans` | New incorrect occurrences of vocabulary names, including distractors. Repetitions count separately. The longest overlapping name wins. |
| `harmed_cases` | Previously exact cases that now contain an error. |
| `changed_case_exact_precision` | Share of changed cases with entirely correct output. |
| `spoken_reference_wer` | Word error rate against the spoken reference. Correct written forms such as `aria-stt` can count as errors here. |

The report gives counts, denominators and, where possible, a grouped
interval for the change in spoken word error rate. The scorer
assigns insertions to the following reference word, or the last word at the end.

## Measure delivery latency

To time delivery with your dictionary and project vocabulary, add them to a
latency corpus. Put the dictionary in `dictionary.txt`, one word per line, and
the project in `project/`, both beside the corpus's `manifest.tsv`. Then run
`aria-bench latency run` with `--depth vocabulary`. Both builds read the same
files.

Use the default `pipeline` runner. `latency run` refuses the vocabulary depth
with `--runner daemon`.

See [Word latency](README.md#word-latency) for aligning the corpus, the run
command and how the bench judges the candidate.

## Run focused diagnostics

For matcher timings, use `microbench OUTPUT` after `--` in the fixture command.
It reports compilation time, estimated memory and warmed calls with 100 to
100,000 names. It records failed compilations.

The streaming pipeline test uses a deterministic recognizer to check the
delivered text and time gaps between releases.

```sh
ARIA_VOCABULARY_PIPELINE_RESULTS="$PWD/streaming-pipeline.json" \
just rust-test aria-voice \
  --release \
  --lib \
  vocabulary_streaming_delivery_benchmark \
  -- \
  --ignored
```

For project vocabulary collection, run the same test command on `aria-indexer`
with `vocabulary_collection_benchmark` as the test name. Set
`ARIA_VOCABULARY_COLLECTION_RESULTS` to a fresh path in a directory with mode
`0700`. Set `ARIA_VOCABULARY_SCAN_DIR` to include a local folder. The report
contains counts and timings and omits filenames and extracted names.

On a Mac, test that the latency bench's field target receives Unicode
insertion and selection replacement, and sees focus loss, on an idle desktop.
Give the test executable Accessibility permission.

```sh
just rust-test aria-bench \
  --lib \
  the_target_receives_unicode_and_replaced_selections_and_sees_focus_loss \
  -- \
  --ignored \
  --test-threads=1
```

See [Word latency](README.md#word-latency) for paired latency comparisons.
