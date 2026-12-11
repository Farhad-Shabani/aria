{{#title Transcribe speech to text in Rust - Quickstart - Using Aria Libraries}}

# Quickstart

Build a Rust program that transcribes a WAV file on your machine and prints the
text.

The program uses Whisper. Every
[speech-to-text engine](./engines.md#speech-to-text) runs behind the same
[`Transcription`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcription.html)
API. To switch engines later, change the Cargo feature and how you load and wrap
the engine.

## Before you start

You need stable Rust from [rustup](https://rustup.rs), and the tools that build
Whisper: a C++ compiler, CMake, and libclang. On a Mac, install the Xcode
command-line tools, and CMake with [Homebrew](https://brew.sh):

```sh
xcode-select --install
brew install cmake
```

On Debian or Ubuntu:

```sh
sudo apt install build-essential cmake libclang-dev
```

## Create the project

1. Create a project and add `aria-stt` with its Whisper engine:

   ```sh
   cargo new speech-demo
   cd speech-demo
   cargo add aria-stt --features whisper
   ```

   `cargo add` writes the latest version into your `Cargo.toml`:

   ```toml
   [dependencies]
   aria-stt = { version = "VERSION", features = ["whisper"] }
   ```

2. Download a small English Whisper model, about 148 MB:

   ```sh
   curl \
     --fail \
     --location \
     --remote-name \
     https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin
   ```

3. Make a recording to transcribe. It must be a 16 kHz, mono, 16-bit WAV file.
   On a Mac, have the system voice say a sentence:

   ```sh
   say \
     -o speech.wav \
     --data-format=LEI16@16000 \
     "Speech recognition runs on your own machine."
   ```

   On Linux, convert a recording you have, as in
   [Prepare the audio](./transcription.md#prepare-the-audio).

## Write the program

Replace `src/main.rs` with
[`transcribe_file.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-stt/examples/transcribe_file.rs):

```rust,no_run
{{#include ../../../crates/aria-stt/examples/transcribe_file.rs}}
```

## Run it

Pass the model's absolute path and the recording:

```sh
cargo run --release -- "$PWD/ggml-base.en.bin" speech.wav
```

The first build compiles Whisper, so it takes longer than later ones. You should
see the sentence you recorded:

```text
Speech recognition runs on your own machine.
```

Whisper also writes its own log lines to standard error.

## Understand the program

- [`Whisper::load`](https://docs.rs/aria-stt/latest/aria_stt/whisper/struct.Whisper.html)
  reads the model into memory.
- `Transcription::streaming` wraps the engine. Keep it and reuse it for every
  recording, so the model loads only once. A streaming transcription transcribes
  a finished file too.
- `transcribe_file` reads the WAV, recognizes its speech, and returns a
  [`Transcript`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcript.html).

Next, [add the engines and features](./workflow.md) your application needs.
