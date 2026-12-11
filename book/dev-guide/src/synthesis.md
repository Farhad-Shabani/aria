{{#title Generate speech in Rust with Kokoro or system voices - Using Aria Libraries}}

# Generate speech

Read text aloud with the system voice, or generate audio with Kokoro to save,
play, or stream to your own player.

## Read text aloud

The system voice needs no model. It speaks through macOS's `say`, or through
`espeak-ng` or `espeak` in `/usr/bin` on Linux. Add it:

```sh
cargo add aria-tts --features system
```

Replace `src/main.rs` with
[`say.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-tts/examples/say.rs):

```rust,no_run
{{#include ../../../crates/aria-tts/examples/say.rs}}
```

To run it:

```sh
cargo run --release
```

You should hear “Hello from Aria.” from your speakers.

[`SystemVoice::speak`](https://docs.rs/aria-tts/latest/aria_tts/system/struct.SystemVoice.html)
returns once the voice finishes. `None` chooses the platform's default voice.
`SpeakingRate::standard()` is the voice's natural pace. The voice runs as a
child process and plays the audio itself, so it gives you no samples to save.

## Save audio with Kokoro

Kokoro generates mono audio at 24 kHz, in US English. Add it with `aria-kit`,
which writes the WAV file:

```sh
cargo add aria-tts --features kokoro
cargo add aria-kit
```

Download the model and its voices, about 354 MB together:

```sh
curl \
  --fail \
  --location \
  --remote-name \
  https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0/kokoro-v1.0.onnx
curl \
  --fail \
  --location \
  --remote-name \
  https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0/voices-v1.0.bin
```

Replace `src/main.rs` with
[`kokoro_wav.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-tts/examples/kokoro_wav.rs):

```rust,no_run
{{#include ../../../crates/aria-tts/examples/kokoro_wav.rs}}
```

Run it with the two files' absolute paths:

```sh
cargo run --release -- "$PWD/kokoro-v1.0.onnx" "$PWD/voices-v1.0.bin"
```

You should see `Wrote hello.wav`, and the file holds the sentence.

[`Kokoro::load`](https://docs.rs/aria-tts/latest/aria_tts/kokoro/struct.Kokoro.html)
reads both files once.
[`Synthesis`](https://docs.rs/aria-kit/latest/aria_kit/synthesis/struct.Synthesis.html)
holds the engine, so keep it and call `start` for each text.
[`SpeechText`](https://docs.rs/aria-kit/latest/aria_kit/synthesis/struct.SpeechText.html)
holds the text to speak. `into_clip` waits for the audio of the whole text.

## Stream the samples

To pass audio to your player as Kokoro makes it, read the session in blocks.
`read` waits for samples and returns how many it wrote, or `0` once the text is
done:

```rust,no_run
# use aria_tts::{kokoro::Kokoro, prelude::*};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let speech = Synthesis::new(Kokoro::load("/ABSOLUTE/PATH/kokoro-v1.0.onnx", "/ABSOLUTE/PATH/voices-v1.0.bin")?);
let mut session = speech.start(&SpeechText::new("Hello from Aria.")?)?;
let mut buffer = [0.0; 1024];
loop {
    let count = session.read(&mut buffer)?;
    if count == 0 {
        break;
    }
    // Send buffer[..count] to a player, at session.sample_rate() Hz.
}
# Ok(())
# }
```

Dropping a session cancels it and waits for its thread to stop. That can take a
moment, so drop it off your UI thread.

## Play through the speakers

To let Aria play the audio, turn on `aria-kit`'s `playback` feature:

```sh
cargo add aria-kit --features playback
```

Then `speak` plays the text through the default output and returns when it ends:

```rust,no_run
# use aria_tts::{kokoro::Kokoro, prelude::*};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let speech = Synthesis::new(Kokoro::load("/ABSOLUTE/PATH/kokoro-v1.0.onnx", "/ABSOLUTE/PATH/voices-v1.0.bin")?);
speech.speak(&SpeechText::new("Hello from Aria.")?)?;
# Ok(())
# }
```

On Linux, playback needs the ALSA headers from
[Add engines](./workflow.md#install-build-tools).

## Choose a voice and speed

`start_with` takes a voice, a speaking rate, and a
[`CancelToken`](https://docs.rs/aria-kit/latest/aria_kit/cancel/struct.CancelToken.html):

```rust,no_run
# use aria_tts::{kokoro::Kokoro, prelude::*};
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let speech = Synthesis::new(Kokoro::load("/ABSOLUTE/PATH/kokoro-v1.0.onnx", "/ABSOLUTE/PATH/voices-v1.0.bin")?);
let voice = Voice::new("af_bella")?;
let rate = SpeakingRate::new(1.2)?;
let text = SpeechText::new("A little faster.")?;
let session = speech.start_with(&text, Some(&voice), rate, &CancelToken::never())?;
# let _ = session;
# Ok(())
# }
```

- A
  [`Voice`](https://docs.rs/aria-kit/latest/aria_kit/synthesis/struct.Voice.html)
  must be in your voices file. Kokoro's default is `af_heart`.
- A
  [`SpeakingRate`](https://docs.rs/aria-kit/latest/aria_kit/synthesis/struct.SpeakingRate.html)
  is a multiplier from 0.25 to 4.0 on the voice's natural pace.
- `SpeechText` trims the text. What's left must be 1 byte to 8 KiB.

To stop speech early, cancel the token, as in
[Blocking and cancellation](./architecture.md#blocking-and-cancellation).

To use the Qwen engine instead, find its feature and model files in
[Engines and models](./engines.md).

Next, find where speech starts and stops with
[Detect speech](./voice-activity.md).
