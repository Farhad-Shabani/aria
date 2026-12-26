# Third-party notices

Third-party files copied into this repository. A file in a published crate has
its notice in that crate's `THIRD-PARTY-NOTICES.md`, linked below. Any other
file has its full notice here. Cargo dependency licenses aren't listed.

## Assistant icons

Aria uses the unmodified Claude, Codex, and Antigravity icons from the
[Agent Client Protocol Registry](https://github.com/agentclientprotocol/registry/tree/5d05ab0e3f8ea5607161424d0658c1bbfb545e42)
under the [Apache License 2.0](LICENSE-APACHE).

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

- `crates/aria-bench/src/word_errors/normalize/` ports Whisper's English text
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

`book/theme/fonts/jost.woff2` is a copy of Jost, copyright 2020 The Jost
Project Authors, under the
[SIL Open Font License 1.1](https://openfontlicense.org/open-font-license-official-text/).

Source: <https://github.com/indestructible-type/Jost>

## DM Mono

`book/theme/fonts/dm-mono-400.woff2` is a copy of DM Mono Regular, copyright
2020 The DM Mono Project Authors, under the
[SIL Open Font License 1.1](https://openfontlicense.org/open-font-license-official-text/).

Source: <https://github.com/googlefonts/dm-mono>

## Streaming Dictation ASR

The following clips in `crates/aria-bench/corpus/dictation/` come from
[Streaming Dictation ASR](https://huggingface.co/datasets/hey-lemon/streaming-dictation-asr/tree/1aa347ee84acd5f8c83e8d0e23532c2e170062b6/data)
by Harras Mansoor, Muhammad Wisal, Hassan Bhatti and Masood Shakir (2026),
under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
Aria trims the clips and adapts the transcripts for scoring.
Frame ranges start at zero and exclude the end frame.

| Clip | Source under `data/` | Frames | Source SHA-256 |
| --- | --- | --- | --- |
| `codes.wav` | `en-dictation/090-claude-chat.wav` | 8800–101760 | `544d7ffa85e7ca504ded18fcf7dffd33c836ed3c42b4bccc9250b8704f44cb54` |
| `deploy.wav` | `en-dictation/026-slack.wav` | 8000–74400 | `225255b91010c6a1c4938b3e9d751a54d5df69d6fcd1095c0dad639d9056afc6` |
| `filler.wav` | `en-dictation/152-mail.wav` | 600000–685600 | `f998018cf8ba0a4c7cbe8b79c2c3501ea865c0f15c4b2a68115260312b9ad2aa` |
| `number.wav` | `en-dictation/068-notion.wav` | 7200–75200 | `644f1209df1e7fc023a426c0e78872f6cf1a2bb45bd5a7c7e231e5362e7d12df` |
| `question.wav` | `en-dictation/084-whatsapp.wav` | 5600–49280 | `868dfd23be2478799b1a49c6ef5ab2c5d8009f743df926a2a08ee931f0ee1d08` |
| `server.wav` | `en-dictation-noise/100-claude-code-noise.wav` | 320–119200 | `2c331349b792996965937936bd3e326dbd9d92bc95959c178a64bb324084ee6c` |

## Parakeet agreement replay traces

`crates/aria-kit/src/transcription/agreement/tests/fixtures/parakeet_traces.jsonl`
holds RMS contours, VAD state sequences, and text hypotheses recorded from
Streaming Dictation ASR (above) and [LibriSpeech `test-clean`](https://www.openslr.org/12)
by Vassil Panayotov et al. (2015), both under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/).
[`crates/aria-kit/THIRD-PARTY-NOTICES.md`](crates/aria-kit/THIRD-PARTY-NOTICES.md)
holds its notice.
