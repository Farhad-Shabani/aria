<h1 align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Farhad-Shabani/aria/main/assets/brand/aria-lockup-inline-animated-dark.svg"><img src="https://raw.githubusercontent.com/Farhad-Shabani/aria/main/assets/brand/aria-lockup-inline-animated.svg" width="320" alt="Aria"></picture></h1>

<p align="center"><b>A local-first voice assistant for the shortest path from thought to action.</b></p>

<p align="center">
  <strong><a href="https://github.com/Farhad-Shabani/aria/releases/latest/download/Aria.dmg" title="Download the macOS desktop app">Download for Mac</a></strong> |
  <a href="https://apps.apple.com/app/id6823881648">iPhone &amp; Apple Watch</a> |
  <a href="https://ariavoice.dev/">Website</a> |
  <a href="https://docs.ariavoice.dev/user-guide/">User Guide</a> |
  <a href="https://docs.ariavoice.dev/dev-guide/">Libraries</a>
</p>

Aria is a voice assistant for macOS and Linux. On a Mac, **right Option (⌥)**
is the default Aria key. Tap it and speak. Aria types your words at the cursor.
Tap it again to stop. Speech recognition runs on your computer by default.

Dictation works without an assistant. On a Mac, you can also
[set up an assistant](https://docs.ariavoice.dev/user-guide/chat.html#before-you-start)
to answer questions or rewrite what you say. For example, speak a rough
draft of an email and have Aria type the polished version into your message.

## Quickstart on a Mac

You need an Apple silicon Mac with macOS 15 or later.

1. Open the
   [Mac download](https://github.com/Farhad-Shabani/aria/releases/latest/download/Aria.dmg)
   and drag **Aria** to **Applications**.
2. Open **Aria** and allow access when setup asks.
3. In **Try Dictation**, tap **right Option (⌥)**, speak, then tap again.
4. Hold **right Option (⌥)** and tap **Command (⌘)** to open the search bar.

On Linux,
[install Aria](https://docs.ariavoice.dev/user-guide/quick-start.html#linux),
then tap **right Alt** to start dictating. Tap again to stop and see your text.

## What it does

- **Dictate on Mac or Linux.** On Mac, see words appear as you speak.
- **[Pick a language](https://docs.ariavoice.dev/user-guide/speech-model.html#choose-a-language)**
  in the Mac search bar. Aria finds a local speech model.
- **Dictate in Persian** with TinyASR on your computer.
- **[Use your project's spellings](https://docs.ariavoice.dev/user-guide/project-spellings.html#choose-a-folder)**
  automatically as you dictate.
- **Dictate from your iPhone or Apple Watch** into an app on any paired Mac.
- **Personalize dictation** with voice filtering, vocabulary, and per-app rules.
- **Ask by voice** with Claude Code, Codex, Antigravity, or a local model.
- **Rewrite** or translate your words with your own prompts.
- **Open a saved dictation** and ask your assistant to summarize or rewrite it.
- **[Transcribe both sides of a call](https://docs.ariavoice.dev/user-guide/transcribe-calls.html)**
  live on Mac.
- **Ask your assistant** for call notes or a list of decisions.
- **[Follow a video](https://docs.ariavoice.dev/user-guide/transcribe-system-audio.html)**
  with a live transcript on Mac.
- **Check your stats** for word counts, speaking speed, and estimated time
  saved.
- **Read** text aloud.

Prompt shortcuts, app rules, phone pairing, and the voice filter need the Mac
app.

## Mac shortcuts

- **Dictate:** Tap **right Option (⌥)** to start and stop, or hold it to speak.
- **Finish:** Press **Return (↩)** to finish dictation and send Return.
- **Cancel:** Press **Esc** to stop. Words already typed stay.
- **Ask your assistant:** Hold **right Option (⌥)** and tap **Shift (⇧)**.
- **Search:** Hold **right Option (⌥)** and tap **Command (⌘)**.

## Privacy

- **Audio** stays local by default. Your phone or watch sends audio to your Mac.
- **Speech server:** If you use one, its operator can hear your audio.
- **[Calls on Mac](https://docs.ariavoice.dev/user-guide/privacy.html#calls):**
  Get everyone's consent. Muting yourself doesn't mute Aria.
- **Call notes:** By default, your assistant gets saved call transcripts.
- In **Settings → Privacy → Calls**, set
  **[After a call, run](https://docs.ariavoice.dev/user-guide/transcribe-calls.html#settings)**
  to **Nothing** to skip notes.
- **Assistants** may send chats, prompts, and project files to the cloud.
- When **Memory** is on, Claude Code gets requests matched to your voice.
- **Memory** also sends your saved facts and dictionary words to Claude Code.
- **History** stays on your computer by default. Aria encrypts it on Mac.
- **Transcripts:** Aria also saves calls and videos as unencrypted text.
- **[Assistants may keep their own records](https://docs.ariavoice.dev/user-guide/privacy.html#chats)**
  even with history off.
- **[Usage stats](https://docs.ariavoice.dev/user-guide/privacy.html#usage-stats)**
  stay local. Clearing history doesn't reset daily totals.

[Read the privacy guide](https://docs.ariavoice.dev/user-guide/privacy.html).

## Other ways to install

On an Apple silicon Mac or on Linux x86_64, run the installer:

```sh
curl -fsSL https://ariavoice.dev/install.sh | bash
```

On a Mac, you can also use Homebrew:

```sh
brew install --cask farhad-shabani/tap/aria
```

## Try Aria from a terminal

```sh
aria dictate          # speak; type into a Mac app or copy the text
aria ask              # speak a question; your assistant answers
aria say "Done for today."
aria stats            # show usage totals
```

On a Mac, choose one of these commands to read along in your terminal:

```sh
aria transcribe start --follow       # audio your Mac plays
aria transcribe start --interactive  # also record your mic during a call
```

Run `aria transcribe stop` to end the recording. **Ctrl-C** with `--follow`
only stops the display.

## For developers

### Libraries

You can use these Rust crates in your own projects, without the Aria daemon.

- `aria-kit`: audio capture, live transcription, text cleanup, and speaker
  tracking
- `aria-stt`: speech-recognition engines
- `aria-tts`: speech-synthesis engines
- `aria-wake`: wake-word detection
- `aria-speaker`: speaker embeddings
- `aria-segmentation`: speaker segmentation
- `aria-web`: the dictation pipeline in the browser, through WebAssembly
- `aria-primitives`: process, file, and socket building blocks

**Example: Transcribe a WAV file with Whisper**

[Download a model and make a recording](https://docs.ariavoice.dev/dev-guide/quick-start.html),
then add the Whisper dependency:

```sh
cargo add aria-stt --features whisper
```

```rust,no_run
use aria_stt::{prelude::*, whisper::Whisper};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Whisper::load("/absolute/path/ggml-base.en.bin")?;
    let transcription = Transcription::streaming(engine);
    let transcript = transcription.transcribe_file("speech.wav")?;
    println!("{}", transcript.as_str());
    Ok(())
}
```

The [library guide](https://docs.ariavoice.dev/dev-guide/) covers models,
audio formats, and the other crates.

### Build from source

```sh
cargo build --release --bin aria
target/release/aria setup       # choose engines and fetch their models
target/release/aria doctor
```

A source build runs as `target/release/aria` in the examples above.

`just app` builds the macOS menu bar app with the daemon inside, into
`clients/build/mac/Build/Products/Release/`. It needs Xcode and XcodeGen.

### Contributing

See
[CONTRIBUTING.md](https://github.com/Farhad-Shabani/aria/blob/main/CONTRIBUTING.md).
Contributors sign a
[CLA](https://cla-assistant.io/Farhad-Shabani/aria) on their first pull
request.

### License

- Daemon, CLI, Mac app, `aria-bench`, `aria-bench-driver`:
  [GPL-3.0-only](https://github.com/Farhad-Shabani/aria/blob/main/LICENSE-GPL).
- Libraries, `aria-testkit`, `aria-bench-speaker`, `proto/`:
  [Apache-2.0](https://github.com/Farhad-Shabani/aria/blob/main/LICENSE-APACHE).
- Copied third-party material:
  [THIRD-PARTY-NOTICES.md](https://github.com/Farhad-Shabani/aria/blob/main/THIRD-PARTY-NOTICES.md).
