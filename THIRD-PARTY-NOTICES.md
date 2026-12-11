# Third-party notices

Third-party files copied into this repository. A file in a published crate has
its notice in that crate's `THIRD-PARTY-NOTICES.md`, linked below. Any other
file has its full notice here. Cargo dependency licenses aren't listed.

## livekit-wakeword

`crates/aria-wake/tests/fixtures/negative.wav` and
`crates/aria-kit/tests/fixtures/speech.wav` are verbatim copies of a test
fixture from livekit-wakeword by LiveKit, Inc., under the Apache License 2.0.
[`crates/aria-wake/THIRD-PARTY-NOTICES.md`](crates/aria-wake/THIRD-PARTY-NOTICES.md)
and [`crates/aria-kit/THIRD-PARTY-NOTICES.md`](crates/aria-kit/THIRD-PARTY-NOTICES.md)
hold its notice.

Source: <https://github.com/livekit/livekit-wakeword>

## gRPC health protocol

`proto/grpc/health/v1/health.proto` comes from
[grpc/grpc-proto](https://github.com/grpc/grpc-proto) by The gRPC Authors,
under the Apache License 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE)). The file
keeps its copyright notice.

## OpenAI Whisper

- `crates/aria-bench/src/stt/normalize/` ports Whisper's English text
  normalizer. `british-american-spelling.json` there is a verbatim copy of
  `whisper/normalizers/english.json`.
- `crates/aria-stt/src/whisper_candle/melfilters.bytes` is Whisper's 80-band
  mel filter bank. It is a verbatim copy of the file in
  [Candle's Whisper example](https://github.com/huggingface/candle/tree/main/candle-examples/examples/whisper),
  which Candle distributes under `MIT OR Apache-2.0`.
  [`crates/aria-stt/THIRD-PARTY-NOTICES.md`](crates/aria-stt/THIRD-PARTY-NOTICES.md)
  holds its notice.

Source: <https://github.com/openai/whisper>

```text
MIT License

Copyright (c) 2022 OpenAI

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## SCOWL

`crates/aria-kit/src/transcription/layer/vocabulary/english.fst` is a
modified extract of SCOWL 2020.12.07 by Kevin Atkinson.
[`crates/aria-kit/THIRD-PARTY-NOTICES.md`](crates/aria-kit/THIRD-PARTY-NOTICES.md)
records how it is built, its source, and its license.

## Silero VAD

`crates/aria-kit/src/voice_activity/silero/silero_vad.onnx` is a verbatim copy
of the Silero VAD v6.2 model by the Silero Team, under the MIT License.
[`crates/aria-kit/THIRD-PARTY-NOTICES.md`](crates/aria-kit/THIRD-PARTY-NOTICES.md)
holds its notice.

Source: <https://github.com/snakers4/silero-vad>

## Jost

`book/user-guide/src/assets/fonts/jost.woff2` is a copy of Jost, copyright
2020 The Jost Project Authors, under the
[SIL Open Font License 1.1](https://openfontlicense.org/open-font-license-official-text/).

Source: <https://github.com/indestructible-type/Jost>

## DM Mono

`book/user-guide/src/assets/fonts/dm-mono-400.woff2` is a copy of DM Mono
Regular, copyright 2020 The DM Mono Project Authors, under the
[SIL Open Font License 1.1](https://openfontlicense.org/open-font-license-official-text/).

Source: <https://github.com/googlefonts/dm-mono>
