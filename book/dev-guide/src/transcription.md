{{#title Transcribe WAV files to text in Rust - Using Aria Libraries}}

# Transcribe a file

Turn a recording into text, in the language you choose, with your project's
names spelled your way. The examples change the [Quickstart](./quick-start.md)
program and use its Whisper model.

## Prepare the audio

`transcribe_file` reads only a nonempty WAV file of 16 kHz, mono, 16-bit PCM. To
convert any recording with `ffmpeg`:

```sh
ffmpeg -i input.m4a -ar 16000 -ac 1 -c:a pcm_s16le speech.wav
```

`transcribe_file` reads the whole file into memory, about 460 MB for each hour
of audio. It accepts up to about 37 hours.

## Choose a language

`transcribe_file` uses `Language::Automatic`. To choose a language, read the
file into a
[`RecordingReader`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.RecordingReader.html)
and pass a
[`Language`](https://docs.rs/aria-kit/latest/aria_kit/transcription/enum.Language.html)
to `transcribe`. In the Quickstart program, replace the `transcribe_file` line
with:

```rust,no_run
# use aria_stt::{prelude::*, whisper::Whisper};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let (model, audio) = ("/ABSOLUTE/PATH/ggml-base.en.bin", "speech.wav");
# let transcription = Transcription::streaming(Whisper::load(model)?);
let mut recording = RecordingReader::from_wav_file(audio)?;
let language: Language = "en".parse()?;
let transcript = transcription.transcribe(&mut recording, &language)?;
# println!("{}", transcript.as_str());
# Ok(())
# }
```

You should see the same sentence as before, now recognized as English.

The model must support the language. `ggml-base.en.bin` knows only English. For
other languages, download a multilingual model, such as `ggml-base.bin`, from
the same [collection](https://huggingface.co/ggerganov/whisper.cpp).

## Spell your project's names

A recognizer writes what it hears, so “cargo dot toml” comes out as words. A
[`VocabularyMatcher`](https://docs.rs/aria-kit/latest/aria_kit/transcription/layer/vocabulary/struct.VocabularyMatcher.html)
turns those words into the names you list. Add it, and any other text layers,
with `with`:

```rust,no_run
# use aria_stt::{prelude::*, whisper::Whisper};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let engine = Whisper::load("/ABSOLUTE/PATH/ggml-base.en.bin")?;
let transcription = Transcription::streaming(engine)
    .with(RemoveHesitations)
    .with(VocabularyMatcher::new(["aria-stt", "Cargo.toml"])?);
# let _ = transcription;
# Ok(())
# }
```

Now “aria dash stt” comes out as `aria-stt`, and “cargo dot toml” as
`Cargo.toml`. Layers run in the order you add them, after recognition:

| Layer | Does |
|---|---|
| [`RemoveHesitations`](https://docs.rs/aria-kit/latest/aria_kit/transcription/layer/struct.RemoveHesitations.html) | Drops English fillers, such as “um” and “uh” |
| [`RemoveRepeats`](https://docs.rs/aria-kit/latest/aria_kit/transcription/layer/struct.RemoveRepeats.html) | Drops consecutive repeats in English. Add after `RemoveHesitations` |
| [`Backtrack`](https://docs.rs/aria-kit/latest/aria_kit/transcription/layer/struct.Backtrack.html) | Applies English self-corrections: “at 3, actually 4” → “at 4” |
| `VocabularyMatcher` | Writes your names, as you list them |

Layers use the language you pass, not the one the model detects.
`transcribe_file` skips English-only layers even with an English-only model.
To run them, pass `&Language::ENGLISH` to `transcribe`.

Use [`Layer::only`](https://docs.rs/aria-kit/latest/aria_kit/transcription/layer/trait.Layer.html#method.only)
to narrow the languages a layer supports. For example,
`.with(vocabulary.only(["en", "de"]))` limits your vocabulary to English and
German. Include `"auto"` to use it with `transcribe_file`.

A matcher doesn't train or prompt the model. With
[`Transcription::streaming`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcription.html),
layers run on each segment, so a name split across two segments stays as said.

To favor words during recognition, pass them to
[`Transcription::favor`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcription.html#method.favor).
Only [Parakeet](./engines.md#speech-to-text) supports favored words. Parakeet on
MLX and the other engines ignore them.

The
[`transcribe.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-stt/examples/transcribe.rs)
example takes names on its command line. You can also test a matcher without a
model. `correct` returns the new text, or `None` when nothing changed:

```rust
# use aria_stt::VocabularyMatcher;
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let names = VocabularyMatcher::new(["aria-stt", "Cargo.toml"])?;
assert_eq!(
    names.correct("aria dash stt and cargo dot toml").as_deref(),
    Some("aria-stt and Cargo.toml"),
);
assert_eq!(names.correct("unchanged"), None);
# Ok(())
# }
```

If the model or the audio doesn't load, see
[Troubleshooting](./troubleshooting.md).

Next, transcribe as someone speaks with [Live audio](./recording.md).
