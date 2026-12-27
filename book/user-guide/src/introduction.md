{{#title Dictation, speech, and voice assistants - Aria User Guide}}

# Welcome to Aria

Aria types what you say into any app, at the cursor. Speech recognition runs on
your computer by default, on Apple silicon Macs and 64-bit Intel or AMD Linux.

Tap **right Option** (Mac) or **right Alt** (Linux), speak, and tap again.
Start with the [Quickstart](./quick-start.md) to install Aria, or see
[Use Aria](./use-aria.md) for the shortcuts.

## What you can do

| Task | Guide |
|---|---|
| Dictate into any app, or from a terminal | [Any app](./macos.md), [Terminal](./terminal-dictation.md) |
| Dictate from your iPhone or Apple Watch | [Connect devices](./connect-devices.md) (Mac) |
| Match your project's spellings | [Project vocabulary](./project-spellings.md) |
| Skip nearby voices while you dictate | [Voice profiles](./speaker-verification.md) (Mac) |
| Find a past dictation, transcript, or chat | [History](./history.md), [Search bar](./search-bar.md) (Mac) |
| Turn speech into finished text with a prompt | [Prompts](./prompts.md) |
| Ask an assistant a question | [Chat](./chat.md) |
| Get a call transcript and a note | [Calls](./transcribe-calls.md) (Mac) |
| Transcribe audio your Mac plays | [Videos and other audio](./transcribe-system-audio.md) (Mac) |
| Hear text read aloud | [Read aloud](./tts.md) |

## Your data

- **Speech:** Aria recognizes speech and reads text aloud on your computer.
  Your audio leaves only when you choose a [speech server](./server.md).
- **Assistants and downloads:** Downloading models needs network access.
  Your assistant may send your request to a cloud service. In chats, it may
  also send project files and skill instructions.
- **Calls:** By default, your assistant receives the transcript to write a
  [call note](./transcribe-calls.md#settings).
- **History:** Aria saves your dictations on your computer by default.

See [Privacy](./privacy.md) for what stays on your device, what leaves it,
and how to delete your data.

## References and libraries

- Look up every command and flag in the [CLI reference](./cli.md).
- If setup or recording fails, see [Troubleshooting](./troubleshooting.md).
- To add speech to your own Rust app, read
  [Using Aria Libraries](../dev-guide/introduction.html).
