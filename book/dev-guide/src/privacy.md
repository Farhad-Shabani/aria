{{#title Speech library privacy and recordings - Using Aria Libraries}}

# Privacy

Learn what the crates send, keep, and read, so you can write your own
application's privacy terms. Your code decides what to save or send.

## Network

The engines run on your machine and send no audio or text anywhere. Only two
things use the network: the build, which downloads crates and ONNX Runtime, and
your own model downloads.

Parakeet on MLX is the exception. It passes a model name to the `parakeet_mlx`
Python package, which loads the model from its own cache and may download it.

The Aria app can also send audio to a speech server you pair, as its
[Privacy](../user-guide/privacy.html#server-inference) page explains.

## Recordings

- Capture keeps each recording in memory and writes no file.
- **A recording holds everything the microphone heard, including other people's
  voices.** By default, it can include up to one second of audio from before
  your code starts it.
- A [`RecordingReader`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.RecordingReader.html) holds
  every sample it hasn't released. Dropping the reader frees them.
- By default, the input device stays in use while your code holds a
  [`Microphone`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.Microphone.html).

## Your files and output

`transcribe_file` reads your WAV and leaves it in place. Transcripts, generated
audio, and speaker embeddings stay in memory until your code saves them.

**An embedding identifies a person's voice.** If you store one, treat it as
personal data: say why you keep it, protect it, and delete it on request.

## Model files

Use model files from sources you trust. Before an engine loads a model file from
disk, Aria checks three things. The path must be absolute, and the file must
belong to you or root. Group and others must not be able to write to it. These
checks don't sandbox the engine, and don't cover the Parakeet on MLX cache.
