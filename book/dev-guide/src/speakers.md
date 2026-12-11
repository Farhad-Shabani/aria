{{#title Speaker recognition and diarization in Rust - Using Aria Libraries}}

# Speaker recognition

Tell whether two recordings hold the same voice, and find who speaks when inside
a recording.

`aria-speaker` turns a voice into an embedding, a vector that sits close to
other embeddings of the same voice. `aria-segmentation` marks which voices speak
in each moment. **An embedding identifies a person's voice, so treat it as
personal data.**

Add both crates, with `aria-kit` for the audio types:

```sh
cargo add aria-speaker aria-segmentation aria-kit
```

## Compare two voices

Download the WeSpeaker model, about 27 MB:

```sh
curl \
  --fail \
  --location \
  --remote-name \
  https://huggingface.co/Wespeaker/wespeaker-voxceleb-resnet34-LM/resolve/main/voxceleb_resnet34_LM.onnx
```

This program,
[`compare_speakers.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-speaker/examples/compare_speakers.rs),
compares the voices in two 16 kHz WAV files with
[`WeSpeaker`](https://docs.rs/aria-speaker/latest/aria_speaker/wespeaker/struct.WeSpeaker.html):

```rust,no_run
{{#include ../../../crates/aria-speaker/examples/compare_speakers.rs}}
```

To test it, make two recordings in one voice and one in another. On a Mac:

```sh
say \
  -v Samantha \
  -o first.wav \
  --data-format=LEI16@16000 \
  "I left my keys on the kitchen table this morning."
say \
  -v Samantha \
  -o second.wav \
  --data-format=LEI16@16000 \
  "The train to the city leaves at half past nine."
say \
  -v Daniel \
  -o third.wav \
  --data-format=LEI16@16000 \
  "Did you check by the front door?"
```

On Linux, use recordings you have, converted as in
[Prepare the audio](./transcription.md#prepare-the-audio).

Run it with the model's absolute path and two recordings:

```sh
cargo run --release -- "$PWD/voxceleb_resnet34_LM.onnx" first.wav second.wav
```

You should see a similarity and a verdict:

```text
similarity 0.86: same speaker
```

Comparing `first.wav` with `third.wav` gives 0.12. At `ENROLLED_THRESHOLD`, 0.5,
or above, the program calls the voices the same. WeSpeaker's
[`embed`](https://docs.rs/aria-kit/latest/aria_kit/speaker/trait.Embedder.html)
returns `None` when a window holds under 0.5 seconds of voice, or is too quiet.

To recognize a voice later, store its embedding and compare new ones against it.
[`Enrollment`](https://docs.rs/aria-kit/latest/aria_kit/speaker/struct.Enrollment.html)
builds one voiceprint from two or more recordings of one person, as the Aria app
does for voice profiles.

## Find who speaks when

The pyannote model,
[`Pyannote`](https://docs.rs/aria-segmentation/latest/aria_segmentation/pyannote/struct.Pyannote.html),
reads 10-second chunks. It gives one answer every 270 samples, about 17 ms. Each
answer says which of up to three voices speak, at most two at a time. Download
it from the
[sherpa-onnx speaker segmentation release](https://github.com/k2-fsa/sherpa-onnx/releases/tag/speaker-segmentation-models):

```sh
curl \
  --fail \
  --location \
  --remote-name \
  https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2
tar xjf sherpa-onnx-pyannote-segmentation-3-0.tar.bz2
```

Give `segment` exactly 160,000 samples. This program,
[`who_speaks.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-segmentation/examples/who_speaks.rs),
pads a short recording with silence or cuts a long one to 10 seconds. Then it
prints how long each voice speaks:

```rust,no_run
{{#include ../../../crates/aria-segmentation/examples/who_speaks.rs}}
```

To test it, join two of the recordings from above into `dialog.wav`, such as
with [SoX](https://sourceforge.net/projects/sox/):

```sh
sox first.wav third.wav dialog.wav
```

Then run the program with the model's absolute path and the recording:

```sh
cargo run --release -- \
  "$PWD/sherpa-onnx-pyannote-segmentation-3-0/model.onnx" \
  dialog.wav
```

You should see time for two of the three voices. Which number each voice gets
can differ:

```text
voice 0: 0.0 s
voice 1: 1.9 s
voice 2: 2.6 s
```

Voice numbers hold only within one chunk. To follow a person across chunks,
embed each voice's frames with WeSpeaker and compare the embeddings.

Next, see how the parts fit together in
[Engines and sessions](./architecture.md).
