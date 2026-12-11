{{#title Transcribe microphone input in Rust - Using Aria Libraries}}

# Live audio

Record from the default microphone and turn the speech into text, either when
the speaker stops or segment by segment as they talk.

**A recording holds everything the microphone hears, including other people's
voices.** It stays in memory until your code drops it. By default, it can
include up to one second of audio from before your code starts it. While your
code holds a
[`Microphone`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.Microphone.html),
the input device stays in use by default.

## Before you start

Add the `microphone` feature:

```sh
cargo add aria-stt --features whisper,microphone
```

On a Mac, allow microphone access for the app that runs your program, such as
Terminal, in **System Settings → Privacy & Security → Microphone**. On Linux,
install the ALSA headers from [Add engines](./workflow.md#install-build-tools).

## Stop with Enter

Replace `src/main.rs` with
[`record.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-stt/examples/record.rs).
It uses the Whisper model from the [Quickstart](./quick-start.md):

```rust,no_run
{{#include ../../../crates/aria-stt/examples/record.rs}}
```

To run it, pass the model's absolute path:

```sh
cargo run --release -- "$PWD/ggml-base.en.bin"
```

Speak, then press Enter. You should see what you said.

[`Session::microphone`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Session.html)
opens the default input and records. `finish` stops the recording, decodes
what's left, and returns the transcript. By default, a recording stops with an
error after 60 seconds. Dropping the session stops the recording and discards
it.

## Show text as you speak

To print text while the speaker talks, read finalized segments, the pieces of
text that won't change. This is
[`live.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-stt/examples/live.rs):

```rust,no_run
{{#include ../../../crates/aria-stt/examples/live.rs}}
```

`Microphone::record` with `StopOnSilence` ends the recording after 1.5 seconds
of silence that follows speech, by default. If no speech starts within 10
seconds, the recording stops with an error. The 60-second limit applies here
too. To end the recording sooner, call `stop` on the
[`Stopper`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.Stopper.html)
that `record` returns, from another thread or a button. `finish` waits for the
recording to end, without stopping it.

{{#include figures/live-timeline.svg}}

The transcript from `finish` holds every segment again. Show it in place of the
segments, never after them. For a short utterance, the first segment may arrive
only after the recording ends.

## Keep transcribing

`StopOnSilence` records one utterance. To transcribe every utterance of a long
recording, record `UntilStopped`, and let an
[`Endpointer`](https://docs.rs/aria-kit/latest/aria_kit/voice_activity/struct.Endpointer.html)
find where each utterance ends. Add `aria-kit` for it. `aria-stt`'s `microphone`
feature already turns on `aria-kit`'s `silero` feature:

```sh
cargo add aria-kit
```

Each utterance is already cut, so
[`Transcription::complete`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcription.html)
decodes it in one pass. This is
[`continuous.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-stt/examples/continuous.rs):

```rust,no_run
{{#include ../../../crates/aria-stt/examples/continuous.rs}}
```

- The endpointer counts positions from its first `push`, which here is the
  recording's start.
- Each utterance opens `LEAD_IN_FRAMES` frames before its `Start`, so its first
  word stays whole.
- `release_before` frees the audio the program no longer needs. Without it,
  memory grows by about 230 MB an hour.
- An utterance still open when the recording ends gets no `End`. Transcribe
  `opened..held_to()` yourself if you need it.

After the hour set by `maximum_duration`, the recording stops with an error.

Next, transcribe audio your application captures itself with
[Your own audio](./own-audio.md).
