{{#title How Aria's speech engines and sessions fit together - Using Aria Libraries}}

# Engines and sessions

Aria's crates split speech work into an engine, the transcription or synthesis
that holds it, and a session. Knowing which is which tells you what to keep and
what to drop.

{{#include figures/engine-sessions.svg}}

## Engines, transcriptions, and sessions

- An **engine** holds the loaded model, such as `Whisper` or `Kokoro`. It lives
  as long as what holds it.
- A **transcription** or **synthesis** holds one engine, how it streams, and
  your text layers. Keep it for your program's life:
  [`Transcription`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcription.html),
  [`Synthesis`](https://docs.rs/aria-kit/latest/aria_kit/synthesis/struct.Synthesis.html).
- A **session** handles one recording, or one text being spoken, until it
  finishes:
  [`transcription::Session`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Session.html),
  [`synthesis::Session`](https://docs.rs/aria-kit/latest/aria_kit/synthesis/struct.Session.html).

Loading a model is the slow step, so load each engine once and keep the
transcription or synthesis that holds it. Every `transcribe`, `start`, or
`Session` call reuses it.

## Contracts in `aria-kit`

`aria-kit` defines what each kind of engine must do, and the engine crates fill
it in. A transcription engine implements
[`Recognizer`](https://docs.rs/aria-kit/latest/aria_kit/transcription/trait.Recognizer.html),
a synthesis engine implements
[`Synthesizer`](https://docs.rs/aria-kit/latest/aria_kit/synthesis/trait.Synthesizer.html),
and so on for speaker embeddings, segmentation, and wake words. Your code talks
to `aria-kit`'s types. To switch engines, change the Cargo feature and how you
load and wrap the engine.

Transcription, synthesis, speaker, and segmentation engines also implement an
`Engine` trait of their kind, with one construction shape:

- `NAME`, the name it goes by in logs and errors.
- `MODEL`, the files to download for it. A transcription engine's `MODEL` also
  names the languages its model understands.
- A `Config` of its own, with `load_from` to load it and `check_from` to find
  its files without loading them. Transcription's `load_from` also takes a
  `CancelToken`.

`check_from` lets you report a missing model before a slow load. Where an engine
has a `load` function, it builds that config for you.

## Calls by audio source

Choose the call by where the audio comes from, and who ends the recording:

| Audio | Call | Who ends it |
|---|---|---|
| [A WAV file](./quick-start.md#write-the-program) | `transcribe_file` | The file's end |
| [Samples you hold](./own-audio.md#transcribe-audio-you-hold) | `transcribe`, on a [`RecordingReader`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.RecordingReader.html) | The samples' end |
| [The default microphone](./recording.md#stop-with-enter) | `Session::microphone` | Your call to `finish` |
| [A recording you feed](./own-audio.md#push-samples-as-they-arrive) | `Session::over` | Whoever feeds it |

## Text while speaking

Some engines decode a growing window of audio until successive predictions
agree on the opening words. Others decode audio in fixed-size chunks.
Either way, a session hands you finalized segments: text
that won't change. `next_finalized` returns the next one, and `None` once the
recording has ended.
[Show text as you speak](./recording.md#show-text-as-you-speak) puts this to
use, and [Engines and models](./engines.md#speech-to-text) marks which engines
give text while speaking.

## Blocking and cancellation

Loading, transcribing, reading samples, and playback block until they finish. In
a UI or an async program, run them on a worker thread, such as with
`std::thread::spawn` or Tokio's `spawn_blocking`.

To stop work early, pass a
[`CancelToken`](https://docs.rs/aria-kit/latest/aria_kit/cancel/struct.CancelToken.html)
to the `_with` form of a call, and cancel a clone of it from anywhere:

```rust,no_run
# use aria_stt::{prelude::*, whisper::Whisper};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let transcription = Transcription::streaming(Whisper::load("/ABSOLUTE/PATH/ggml-base.en.bin")?);
let mut recording = RecordingReader::from_wav_file("speech.wav")?;
let cancel = CancelToken::new();
let worker = {
    let cancel = cancel.clone();
    std::thread::spawn(move || {
        transcription.transcribe_with(&mut recording, &Language::Automatic, &cancel)
    })
};
cancel.cancel();
if let Err(TranscriptionError::Cancelled) = worker.join().expect("the worker panicked") {
    println!("canceled");
}
# Ok(())
# }
```

The call returns `TranscriptionError::Cancelled` if the token fires before the
work ends. `Synthesis::start_with` and `speak_with` take a token the same way.

Next, choose an engine in [Engines and models](./engines.md).
