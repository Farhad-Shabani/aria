{{#title How the Aria app is built on its speech crates - Using Aria Libraries}}

# Inside the Aria app

The Aria app is these library crates plus a daemon that composes them. Its
source shows one way to build a full dictation product on them.
The app's own crates have their own [license](./introduction.md#licensing).

## The layers

Each crate depends only on the crates below it, and on the library crates:

| Crate | Owns |
|---|---|
| `aria` | Command-line tool, setup, and `aria doctor` |
| `aria-daemon` | Background process that wires parts and serves requests |
| `aria-voice` | Dictation, Mac Audio, speech output, voice profiles, history |
| `aria-indexer` | Project names and dictionary for dictation spelling |
| `aria-assistant` | Asks, replies, and memory |
| `aria-settings` | Settings file, `~/.aria/settings.toml` |
| `aria-platform` | OS layer: typing text, the Aria key, and secrets |
| `aria-provider` | Local model server client for cleanup and asks |

`aria-voice`, `aria-indexer`, and `aria-assistant` never import one another.
The daemon wires them together in
[`assembly.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-daemon/src/daemon/assembly.rs).

## The daemon

The daemon runs in the background and serves gRPC on a Unix socket,
`daemon.sock`. The CLI and the macOS app are both its clients. The protocol
lives in
[`proto/aria/daemon/v1`](https://github.com/Farhad-Shabani/aria/tree/main/proto/aria/daemon/v1),
in files such as `dictation.proto` and `speech.proto`.

A persistent daemon loads the speech model once and reuses it for every
dictation, as [Engines and sessions](./architecture.md) suggests.

## One dictation

When you tap the Aria key, a dictation moves through these steps:

1. **Capture.** The daemon records from the microphone with `aria-kit`'s
   `Microphone`. It can keep the stream open between dictations, so the first
   word said on the key press isn't cut.
2. **Hearing.** `aria-voice` decodes the recording with the chosen `aria-stt`
   engine on one thread. On another, Silero finds speech and a speaker tracker
   follows who speaks. A gate holds each decoded segment until its speaker is
   judged. With **Only type my voice** on, the gate drops other people's words.
3. **Rewrites.** With cleanup on, each released segment drops fillers and
   repeated words before `VocabularyMatcher` spells your project and dictionary
   names. A transcript typed whole also runs `Backtrack` first, and a local
   model last if one is set.
4. **Delivery.** `aria-platform` types the text into the app in front. A
   `Caret` keeps the spacing right.

For what the app itself stores and sends, read
[Privacy](../user-guide/privacy.html) in the Aria User Guide.

Next, look up each engine and its model files in
[Engines and models](./engines.md).
