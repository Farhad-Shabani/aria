{{#title Speech recognition and synthesis in Rust - Using Aria Libraries}}

# Welcome to Aria

Aria's Rust crates add on-device speech recognition, synthesis, and speaker
analysis to your application. The same crates power the Aria app.

This guide assumes you know Rust and Cargo. Downloading crates and models needs
network access. Read [Privacy](./privacy.md) before you process personal
recordings. For the app itself, read the
[Aria User Guide](../user-guide/introduction.html).

## What you can build

Start with the [Quickstart](./quick-start.md), which transcribes a WAV file
with Whisper. Then:

- [Transcribe a file](./transcription.md), [live audio](./recording.md), or
  [your own audio](./own-audio.md).
- [Generate speech](./synthesis.md), or read text aloud.
- [Detect speech](./voice-activity.md) in a recording or a stream.
- [Tell voices apart](./speakers.md), and find who speaks when.

## The crates

| Crate | Does |
|---|---|
| `aria-stt` | Speech to text |
| `aria-tts` | Text to speech |
| `aria-kit` | Audio types, engine contracts, and speech detection |
| `aria-speaker` | Voice embeddings |
| `aria-segmentation` | Who speaks when |
| `aria-wake` | Wake-word detection |
| `aria-web` | Whisper in WebAssembly |

The other crates depend on `aria-kit`. [Engines and models](./engines.md) lists
every engine with its Cargo feature, model files, and platforms. To learn how
the pieces fit, read [Engines and sessions](./architecture.md).

## Licensing

The crates in this guide are Apache-2.0. The Aria app and its own crates are
GPL-3.0-only. None of the crates in this guide depends on them.

Engine dependencies and model weights have their own licenses. Check them before
you ship. The repository lists bundled third-party material in
[THIRD-PARTY-NOTICES.md](https://github.com/Farhad-Shabani/aria/blob/main/THIRD-PARTY-NOTICES.md).
