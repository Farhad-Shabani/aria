{{#title Transcribe audio from your own source in Rust - Using Aria Libraries}}

# Your own audio

Transcribe audio your application already has, such as a stream from its own
audio stack, a network call, or a buffer in memory. The examples use the Whisper
model from the [Quickstart](./quick-start.md), and need `aria-kit` for the
audio types:

```sh
cargo add aria-kit
```

## Push samples as they arrive

[`Recording::open`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.Recording.html)
returns the two ends of one recording. Give the reader to a session, and push
audio into the writer from another thread:

```rust,no_run
# use aria_kit::audio::{Recording, ResampleError, Resampler};
# use aria_stt::{prelude::*, whisper::Whisper};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let transcription = Transcription::streaming(Whisper::load("/ABSOLUTE/PATH/ggml-base.en.bin")?);
# let chunks: Vec<Vec<f32>> = Vec::new();
let (reader, mut writer) = Recording::open();
let mut session = Session::over(&transcription, &Language::Automatic, reader)?;

std::thread::spawn(move || -> Result<(), ResampleError> {
    let mut resampler = Resampler::new(48_000)?;
    for chunk in chunks {
        resampler.push(&chunk, |block| writer.push(block))?;
    }
    resampler.finish(|block| writer.push(block))?;
    writer.finish();
    Ok(())
});

while let Some(segment) = session.next_finalized()? {
    println!("{}", segment.as_str());
}
let transcript = session.finish()?;
# println!("{}", transcript.as_str());
# Ok(())
# }
```

You should see each segment as it's finalized, then the whole transcript.

- A recording holds 16 kHz mono samples.
  [`Resampler`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.Resampler.html)
  converts mono audio from any rate. Mix stereo down to mono before you push it.
- `finish` on the writer ends the recording. If the writer drops without it, the
  session ends with an error.
- `next_finalized` waits for audio, and
  [`Session::finish`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Session.html) waits for the
  writer to finish. So push from a thread other than the one that reads.

## Transcribe audio you hold

For samples you already have in full, build a finished recording:

```rust,no_run
# use aria_stt::{prelude::*, whisper::Whisper};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let transcription = Transcription::streaming(Whisper::load("/ABSOLUTE/PATH/ggml-base.en.bin")?);
# let samples: Vec<f32> = Vec::new();
let mut recording = RecordingReader::from_samples(&samples);
let transcript = transcription.transcribe(&mut recording, &Language::Automatic)?;
# println!("{}", transcript.as_str());
# Ok(())
# }
```

`from_samples` takes 16 kHz mono samples. Convert others first with
`Resampler::convert`.

## Add spaces at the cursor

Typed into a text field, a segment can glue onto the text before the cursor:
“Hello.” then “How are you” becomes “Hello.How are you”.
[`Caret`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Caret.html)
adds the missing space. Give it the text on each side of the cursor, then type
what `insert` returns:

```rust
use aria_stt::Caret;

let mut caret = Caret::between("Hello.", "");
assert_eq!(caret.insert("How are you"), " How are you");
assert_eq!(caret.insert("today?"), " today?");
```

Keep one caret for the whole dictation. If you can't read the field,
`Caret::default()` adds no space before the first insert, and still spaces later
segments.

Next, turn text back into speech with [Generate speech](./synthesis.md).
