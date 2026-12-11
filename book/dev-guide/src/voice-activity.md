{{#title Detect speech in audio with Silero VAD in Rust - Using Aria Libraries}}

# Detect speech

Find where people speak in a recording, or follow speech in a live stream, with
[`SileroVad`](https://docs.rs/aria-kit/latest/aria_kit/voice_activity/struct.SileroVad.html),
the Silero voice activity detector. The model ships inside `aria-kit`, so
there's nothing to download. Add it:

```sh
cargo add aria-kit --features silero
```

## Find speech in a file

This program,
[`speech_regions.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-kit/examples/speech_regions.rs),
prints where speech starts and stops in a 16 kHz WAV file:

```rust,no_run
{{#include ../../../crates/aria-kit/examples/speech_regions.rs}}
```

To test it, make a recording with a pause. On a Mac:

```sh
say \
  -o pauses.wav \
  --data-format=LEI16@16000 \
  "Turn on the lights. [[slnc 1500]] Then lock the door."
```

On Linux, convert a recording you have, as in
[Prepare the audio](./transcription.md#prepare-the-audio).

Then run the program on it:

```sh
cargo run --release -- pauses.wav
```

You should see one line for each region of speech:

```text
speech from 0.00 s to 1.16 s
speech from 2.56 s to 3.72 s
```

`fill` reads the whole file into memory. `speech_regions` scores the whole
recording, then widens each region a little on both sides, so it keeps quiet
word edges. Use it to find *when* someone spoke. To pass speech to a model, use
`speech` instead. It also returns the speech samples, without that padding.

## Follow a live stream

To score audio as it arrives, give
[`probability`](https://docs.rs/aria-kit/latest/aria_kit/voice_activity/trait.VoiceActivityDetector.html#tymethod.probability)
one frame at a time: 512 samples of 16 kHz, 16-bit audio. A frame counts as
speech at `SPEECH_THRESHOLD` or above:

```rust,no_run
use aria_kit::voice_activity::{SPEECH_THRESHOLD, SileroVad, VoiceActivityDetector};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let mut vad = SileroVad::load()?;
let frame = vec![0_i16; SileroVad::FRAME_SAMPLES];
let probability = vad.probability(&frame)?;
println!("speech: {}", probability >= SPEECH_THRESHOLD);
# Ok(())
# }
```

You should see `speech: false`, because the frame holds silence.

The model carries what it heard from frame to frame. Call `reset` before a new
stream. `speech_regions` and `speech` also start that state over, so don't call
them on a detector that's scoring a stream.

To cut a stream where each utterance ends, wrap the detector in an
[`Endpointer`](https://docs.rs/aria-kit/latest/aria_kit/voice_activity/struct.Endpointer.html),
as [Keep transcribing](./recording.md#keep-transcribing) does. Microphone
recordings with `StopOnSilence` already use it.

Next, tell voices apart with [Speaker recognition](./speakers.md).
