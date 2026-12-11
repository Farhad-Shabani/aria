{{#title Fix build, model, and audio errors in Aria's Rust crates - Using Aria Libraries}}

# Troubleshooting

Find the symptom you see, then follow its checks.

## The build fails

- If the error names CMake, a C++ compiler, or libclang, install the tools in
  [Install build tools](./workflow.md#install-build-tools).
- If the error names ALSA or pkg-config on Linux, install the ALSA headers from
  the same section.
- If the build can't download ONNX Runtime, check your network. You can also
  point `ORT_LIB_LOCATION` at libraries you have, as in
  [Check the build](./workflow.md#check-the-build).

## The model doesn't load

- Pass the model's absolute path.
- The file must belong to you or root. Group and others must not be able to
  write to it, as with `chmod 644`.
- Check that the file is the one the engine expects. Whisper reads a GGML file.
  [Engines and models](./engines.md) lists every engine's files.

To report a missing model before a slow load, call `check` first, as in
[Choose an engine at run time](./workflow.md#choose-an-engine-at-run-time).

## The audio doesn't load

`transcribe_file` reads only a 16 kHz, mono, 16-bit WAV file. Convert others as
in [Prepare the audio](./transcription.md#prepare-the-audio). For audio you hold
in memory, see [Your own audio](./own-audio.md).

## No speech

[`TranscriptionError::NoSpeech`](https://docs.rs/aria-kit/latest/aria_kit/transcription/enum.TranscriptionError.html)
means the recording held silence, or the model recognized no words.

- From a file, play it and check that it holds speech.
- From the microphone on a Mac, check that the app that runs your program has
  microphone access, as in [Live audio](./recording.md).

## A recording stops with an error

- `no speech was detected within 10s` means `StopOnSilence` heard no speech in
  time. Start speaking sooner, or record `UntilStopped`.
- `recording exceeded its safety deadline` means it ran past its limit, 60
  seconds by default. Raise it with `maximum_duration` on
  [`Microphone::builder`](https://docs.rs/aria-kit/latest/aria_kit/audio/struct.Microphone.html), as [Keep transcribing](./recording.md#keep-transcribing) does.

To report a bug, open an issue on
[GitHub](https://github.com/Farhad-Shabani/aria/issues).
