{{#title Privacy, local speech, and saved data - Aria User Guide}}

# Privacy

Aria keeps your voice and text on your computer by default, with no built-in
analytics. Speech recognition, reading aloud, and history stay on your device.

These features send data elsewhere:

| Feature | Sends | To | Default |
|---|---|---|---|
| [Speech server](#server-inference) | Your audio | Your server | Off |
| [Text cleanup](#text-cleanup-with-a-local-model) | Dictation text | Local server, may forward | Off |
| [Chat](#chats) | Request, files, skills | Assistant, maybe cloud | When you ask |
| [Prompts](#prompts) | Words and prompt | Assistant, maybe cloud | When you run one |
| [Memory](#memory) | Spoken request text | Claude | Off |
| [Updates](#updates) | IP address, app version | GitHub | On (Mac) |

## Dictations

Recordings stay in memory while Aria transcribes them. With **Save history**
on, Aria may keep audio if recording or transcription fails, even with
**Keep audio for 24 hours** off. Dictation never records other apps' sound. Only
[Mac Audio](./transcribe-system-audio.md) does.

- **Saved entries:** See [History](./history.md#saving) for retention limits.
  Each entry also keeps its
  [project folder](./project-spellings.md#project-folder) path. Saved audio can
  include background voices, even ones **Only type my voice** skipped.
- **iPhone and Apple Watch:** Both stream audio to your Mac without saving it.
  When your Mac saves history, your iPhone keeps the text of the last 50 phone
  and watch dictations, excluded from backups. Your iPhone syncs the latest 5
  to your Apple Watch.

## Text cleanup {#text-cleanup-with-a-local-model}

When **Clean up text** uses a [local model](./cleanup.md#use-a-local-model),
Aria sends each dictation's finished text to it. Aria connects only to a
loopback address on your computer, but that server decides where the text goes
next. A proxy or cloud model sends it off your computer.

## Speech server {#server-inference}

Once you switch recognition to a [speech server](./server.md), Aria sends your
audio to it over an encrypted connection. Your voice profile and corrections
stay on your computer.

- **What the server sees:** Whoever runs the server can hear your audio and read
  the text. Encryption protects audio in transit, not from the operator. The
  server keeps no history and holds audio only while transcribing.
- **Voice filtering:** **Only type my voice** checks the speaker before upload
  only when [**Deliver**](./macos.md#output-and-delivery) is **After recording
  stops**, or when you transcribe again. With **While speaking**, audio leaves
  before the check. Either way, other voices can still get through.
- **How to stop uploads:** On a Mac, turn off **Recognize speech on your
  server** in **Settings → Recognition**. In a terminal, run
  `aria setup --local`.

## Clipboard and apps

- **Clipboard:** Copied text is visible to apps and clipboard managers. So is
  text Aria pastes through the clipboard on Linux or into a Mac terminal. Aria
  asks clipboard managers to skip it on Mac and Linux, but they may ignore that
  hint.
- **Key presses:** Aria watches for your Aria shortcuts. On a Mac, it also
  watches **Return**, **Esc**, and whether you edit while dictating. It never
  records or logs what you type.
- **Linux keyboard access:** The [udev rule](./permissions.md#on-linux) for the
  Aria key lets every program you run read every key and send input.
- **Focused text fields on a Mac:** Aria reads text beside the cursor for
  spacing, streaming, and inline previews. For [undo](./macos.md#cancel-with-esc),
  Aria reads the text it typed and, in a terminal, the screen and sometimes its
  scrollback. Aria skips password fields and never saves or logs what it reads.

## Chats

Aria sends your request to the assistant you choose.

- **Cloud assistants:** Claude Code, Codex, and Antigravity may send your
  request and project files to cloud services. Read-only settings limit file
  changes, not what your assistant can send.
- **Personal skills:** Your assistant may send skill names, descriptions, and
  instructions to its service. Aria tries to delete its temporary copies
  after each request. Your assistant may keep its own copies.
- **Antigravity:** Even with **Save history** off, Antigravity saves chats in
  `~/.aria/antigravity/` for follow-up questions.
- **Signing in:** Your assistant keeps your credentials. Aria doesn't save
  sign-in links or one-time codes.

- **Local Provider:** Sends your request to `provider.endpoint`, plus the chat
  so far when history is on. If `provider.endpoint` isn't set on a Mac, Settings
  picks the first server that answers on a common port. That server decides
  where the text goes next.
- **History and deletion:** With history on, Aria keeps chats for up to 30 days.
  Clearing history or deleting a chat leaves your assistant's own records.
- **Prompts in chat:** Aria sends the prompt's instructions with your first
  message. The prompt doesn't change which project files your assistant
  can read.
- **Chats from history:** Aria sends the entry's text and keeps a copy in
  the chat. If you delete the entry, the copy stays until you delete the chat.

## Prompts

[Prompts](./prompts.md) send your words and the prompt's instructions to your
assistant, as [chats](#chats) do. Running a prompt on a history entry sends that
entry's text, such as a whole transcript.

- **Access:** Outside [chats](#chats), Aria runs prompts without your project,
  earlier chats, or Memory. It asks your assistant to turn off tools for
  reading files, searching the web, and running commands.

- **History:** Aria doesn't save prompt recordings in history. With history on,
  Aria saves a result under its entry and deletes it with that entry.

## Memory

[Memory](./memory.md) is off by default.

- **What it sends:** When on, Memory saves requests you speak in your own voice
  and sends that text to Claude, even from **Local Provider** chats. Aria asks
  Claude not to save those runs locally, though earlier versions didn't.
- **Storage and deletion:** Memory lives in `~/.aria/memory/` (or `memory.dir`),
  readable only by you and administrators. Aria deletes a saved request once
  it's both 30 days old and checked for facts. Facts and learned words stay
  until you run `aria memory clear`, even with Memory off.

## Updates

About twice a day, the Mac app checks GitHub for a release. GitHub sees what any
download shows, such as your IP address and app version. To stop it, turn off
**Automatically check for updates** in **Settings → About**.

## Files and folders

| Data | On a Mac | On Linux |
|---|---|---|
| Aria history, with its audio | Encrypted | Not encrypted |
| Memory | Encrypted, except `profile.md` | Not encrypted |
| Transcript files | Not encrypted | Not encrypted |
| Pairing keys | In your Keychain | Unencrypted `.key` files |

- **Encryption limits:** On a Mac, Aria stores encryption and pairing keys in
  your default Keychain. On Linux, only your account can read `.key` files.
  Encryption protects files on disk, not your logged-in account, and deletion
  isn't secure erasure.
- **Settings:** `~/.aria/settings.toml` holds no recordings, transcripts, or
  credentials. Only you and administrators can read it. A paired phone can
  change only language, output, delivery, voice filtering, project vocabulary,
  and history settings.
- **Transcripts:** [Transcripts](./transcribe-system-audio.md#transcript-files)
  never expire, and deleting a history entry deletes its file. With history off
  or full, unsaved transcripts wait in `~/.aria/unsaved` until you save or
  discard them.
- **[Project vocabulary](./project-spellings.md):** By default, Aria reads
  text files in your project. It skips `.gitignore` matches, `.env*` files
  and common key files, but it can't detect every secret. The word list
  stays in memory. Names you dictate can appear in saved history or go to
  [text cleanup](#text-cleanup-with-a-local-model).
- **Voice profiles:** A voice profile can identify you. It stays in your home
  folder, so backups such as Time Machine include it.
