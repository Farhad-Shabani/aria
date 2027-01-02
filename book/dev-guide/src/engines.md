{{#title Speech engines, Cargo features, and models - Using Aria Libraries}}

# Engines and models

Look up each engine's Cargo feature, its model files, and where it runs. Sizes
are the downloads for the files each section names. Engines run on macOS and
Linux unless a line says otherwise.

## Speech to text

Every engine here is in `aria-stt`. Load an engine with its `load` function,
then wrap it in a [`Transcription`](https://docs.rs/aria-kit/latest/aria_kit/transcription/struct.Transcription.html).

| Engine | Feature | Download | Text while speaking |
|---|---|---|---|
| Whisper | `whisper` | 874 MB | Yes |
| Parakeet | `parakeet` | 801 MB | Yes |
| Moonshine | `moonshine` | 67 MB | Yes |
| Nemotron | `nemotron` | 2.5 GB | Yes |
| Cohere Transcribe | `cohere` | 3.2 GB | No |
| TinyASR | `tinyasr` | 68 MB | Yes |
| Whisper on Candle | `whisper-candle` | 153 MB | No |
| Parakeet on MLX | `parakeet-mlx` | On first use | No |

- Whisper reads one GGML file from
  [whisper.cpp](https://huggingface.co/ggerganov/whisper.cpp). The app uses
  `large-v3-turbo-q8_0`. It runs on whisper.cpp, with Metal on a Mac.
- Parakeet, Moonshine, Nemotron, and Cohere run on ONNX Runtime. Each reads the
  files its `MODEL` constant lists, from one folder:
  [Parakeet](https://docs.rs/aria-stt/latest/aria_stt/parakeet/constant.MODEL.html),
  [Moonshine](https://docs.rs/aria-stt/latest/aria_stt/moonshine/constant.MODEL.html),
  [Nemotron](https://docs.rs/aria-stt/latest/aria_stt/nemotron/constant.MODEL.html),
  [Cohere](https://docs.rs/aria-stt/latest/aria_stt/cohere/constant.MODEL.html).
- TinyASR runs the [Persian model](https://huggingface.co/FarhadShabani/tinyasr-fa-onnx-int8)
  on ONNX Runtime. Keep `encoder.onnx`, `decoder.onnx`, `joiner.onnx`,
  `tokens.txt`, and `language.txt` in one folder. For other exports,
  `language.txt` must contain just the model's language code.
- Whisper on Candle runs in pure Rust, and also builds for WebAssembly. It reads
  the files [its `MODEL`](https://docs.rs/aria-stt/latest/aria_stt/whisper_candle/constant.MODEL.html) lists.
- Parakeet on MLX runs only on a Mac, in a Python child process with MLX. That
  process downloads its own model.

An engine without text while speaking takes `Transcription::complete` in place
of `Transcription::streaming`, and decodes each recording whole.

`parakeet-gpu` runs Parakeet on a Mac's GPU. A program built with it loads
`libwebgpu_dawn.dylib` at launch. Ship that library beside the executable, and
give the executable an rpath that finds it, such as `@executable_path`.

To choose the engine at run time, see
[Choose an engine at run time](./workflow.md#choose-an-engine-at-run-time).

## Text to speech

Every engine here is in `aria-tts`.

| Engine | Feature | Download |
|---|---|---|
| System voice | `system` | None |
| Kokoro | `kokoro` | 354 MB |
| Qwen | `qwen` | 2.5 GB |

- The system voice runs macOS's `say`, or `espeak-ng` or `espeak` on Linux.
- Kokoro reads `kokoro-v1.0.onnx` and `voices-v1.0.bin` from
  [kokoro-onnx](https://github.com/thewh1teagle/kokoro-onnx/releases/tag/model-files-v1.0),
  on ONNX Runtime.
- Qwen reads two folders, from
  [Qwen3-TTS-12Hz-0.6B-CustomVoice](https://huggingface.co/Qwen/Qwen3-TTS-12Hz-0.6B-CustomVoice)
  and [Qwen3-TTS-Tokenizer-12Hz](https://huggingface.co/Qwen/Qwen3-TTS-Tokenizer-12Hz).
  It runs on Candle, in pure Rust.

On a Mac, build Qwen with `qwen-accelerate`. `qwen-metal` also exists, but
Candle can crash while it starts Metal.

## Voice analysis

Every engine here runs on ONNX Runtime.

| Engine | Crate | Feature | Download |
|---|---|---|---|
| Silero speech detection | `aria-kit` | `silero` | Bundled |
| openWakeWord | `aria-wake` | `openwakeword` | – |
| livekit-wakeword | `aria-wake` | `livekit` | – |
| WeSpeaker embeddings | `aria-speaker` | None | 27 MB |
| pyannote segmentation | `aria-segmentation` | None | 7 MB |

- WeSpeaker reads `voxceleb_resnet34_LM.onnx` from
  [wespeaker-voxceleb-resnet34-LM](https://huggingface.co/Wespeaker/wespeaker-voxceleb-resnet34-LM).
- pyannote reads `model.onnx` from the
  [sherpa-onnx release](https://github.com/k2-fsa/sherpa-onnx/releases/tag/speaker-segmentation-models).
- Both wake-word engines read `melspectrogram.onnx` and `embedding_model.onnx`
  from
  [openWakeWord's v0.5.1 release](https://github.com/dscripka/openWakeWord/releases/tag/v0.5.1),
  plus a classifier for your phrase.

A classifier must match its engine's input and output names and shapes, which
`aria-wake` checks when it loads one. Published classifiers may not match.

## In the browser

`aria-web` runs Whisper on Candle in a web page. Built for
`wasm32-unknown-unknown`, it exposes one `Dictation` type to JavaScript. Create
it from the model's bytes, push 16 kHz mono audio, and call `finish` for the
text.
