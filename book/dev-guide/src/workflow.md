{{#title Add Aria's speech engines to a Rust project - Using Aria Libraries}}

# Add engines

Add the crates and engines your application needs, then check that they build.
The crates need no Aria app, daemon, or settings file.

## Add the crates

In `aria-stt`, `aria-tts`, `aria-wake`, and `aria-kit`, each engine sits behind
a Cargo feature. None is on by default. Add the crate for your task, with the
engine this guide uses:

| To add | Crate | Feature |
|---|---|---|
| Speech to text with Whisper | `aria-stt` | `whisper` |
| Microphone input | `aria-stt` | `microphone` |
| The system voice | `aria-tts` | `system` |
| Text to speech with Kokoro | `aria-tts` | `kokoro` |
| Speech detection with Silero | `aria-kit` | `silero` |
| Speaker recognition | `aria-speaker`, `aria-segmentation` | None |

Add each with its feature, for example:

```sh
cargo add aria-tts --features kokoro
```

Kokoro and speaker recognition also need `aria-kit` for the audio types. To
choose another engine, find its feature in [Engines and models](./engines.md).

## Install build tools

The crates build on macOS and Linux. Some features build native code. Install
what yours need:

- `whisper` needs a C++ compiler, CMake, and libclang.
- On Linux, `microphone` and `aria-kit`'s `playback` need the ALSA development
  headers and pkg-config.
- On Linux, `system` needs `espeak-ng` or `espeak` in `/usr/bin` when the
  program runs.

On a Mac, the Xcode command-line tools give you the compiler and libclang.
Install CMake with [Homebrew](https://brew.sh):

```sh
xcode-select --install
brew install cmake
```

On Debian or Ubuntu, this installs every tool above:

```sh
sudo apt install \
  build-essential \
  cmake \
  libclang-dev \
  libasound2-dev \
  pkg-config \
  espeak-ng
```

## Check the build

To build your dependencies without running anything:

```sh
cargo check
```

The build succeeded if it ends with a `Finished` line.

Most engines, and `microphone`, run ONNX models and need ONNX Runtime.
[Engines and models](./engines.md) says which. The build downloads ONNX Runtime
and checks its hash. To use ONNX Runtime libraries you already have, point
`ORT_LIB_LOCATION` at their folder. They must be the version the `ort` crate
expects. To build with them:

```sh
ORT_LIB_LOCATION=ORT_LIB_DIR cargo check
```

Models aren't part of the build, except Silero, which `aria-kit` bundles. Each
page shows how to download the model it uses.

## Choose an engine at run time

To let your users pick the speech-to-text engine, build the features you offer
and load the choice through
[`EngineConfig`](https://docs.rs/aria-stt/latest/aria_stt/enum.EngineConfig.html):

```rust,no_run
use aria_stt::{EngineConfig, prelude::*, whisper::WhisperConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = EngineConfig::Whisper(WhisperConfig::new("/ABSOLUTE/PATH/ggml-base.en.bin"));
    config.check()?;
    let stream = config.stream().ok_or("this engine gives no text while speaking")?;
    let recognizer = config.load(&CancelToken::never())?;
    let transcription = Transcription::stream(stream, recognizer);
    let transcript = transcription.transcribe_file("speech.wav")?;
    println!("{}", transcript.as_str());
    Ok(())
}
```

With the Quickstart's model and recording, it prints the sentence you
recorded.

- `check` finds the model files without loading them, so a missing file fails
  before the slow load.
- `stream` returns `None` for an engine that gives no text while speaking. Wrap
  that engine's recognizer with
  [`Transcription::complete`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcription.html#method.complete) instead.
- `EngineConfig` has a variant for each engine feature you build. A `match` on
  it needs a wildcard arm.

Next, [transcribe a file](./transcription.md) with the options your application
needs.
