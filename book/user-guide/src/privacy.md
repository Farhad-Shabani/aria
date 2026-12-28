{{#title Privacy, local speech, and saved data - Aria User Guide}}

# Privacy

By default, your audio and history stay on your computer. Speech recognition
and reading aloud run there too. Aria never sends your
[usage stats](#usage-stats) off your computer.

These features send data elsewhere:

| Feature | Sends | To | Default |
|---|---|---|---|
| [Speech server](#server-inference) | Your audio | Your server | Off |
| [Text cleanup](#text-cleanup-with-a-local-model) | Dictation text | Local server, may forward | Off |
| [Chat](#chats) | Request, files, skills | Assistant, maybe cloud | When you ask |
| [Prompts](#prompts) | Words and prompt | Assistant, maybe cloud | When you run one |
| [Call notes](#calls) | Transcript | Assistant, maybe cloud | On (Mac) |
| [Memory](#memory) | Spoken request text | Claude | Off |
| [Updates](#updates) | IP address, app version | GitHub | On (Mac) |

## Dictations

Dictation never records other apps' sound. Your recording stays in memory
during transcription. With **Save history** on, Aria may keep the audio if
recording or transcription fails, even with **Keep audio for 24 hours** off.

- **Saved entries:** See [History](./history.md#saving) for retention limits.
  Each entry also keeps its
  [project folder](./project-spellings.md#project-folder) path. Saved audio can
  include background voices, even ones **Only type my voice** skipped.
- **iPhone and Apple Watch:** Both stream audio to your Mac without saving it.
  When your Mac saves history, your iPhone keeps the text of the last 50 phone
  and watch dictations, excluded from backups. Your iPhone syncs the latest 5
  to your Apple Watch.

## Calls

Aria can detect a [call](./transcribe-calls.md) without listening to or
recording it. It checks which apps play sound or use a microphone.
To stop these checks, turn off [call offers](./transcribe-calls.md#settings),
including any you turned on for individual apps.

- **Browser calls:** Aria reads the active tab's address in your browser's
  main window to identify Google Meet, Zoom, or Microsoft Teams. It can
  start checking before you click **Transcribe** and keeps checking during
  the offer or recording until it recognizes the site. It never saves or
  sends the address. Reading the address requires
  [**Device Control and Data Access**](./permissions.md#on-a-mac)
  (**Accessibility** before macOS 27).
- **While you record:** A call recording captures what your Mac plays and
  what your microphone picks up. **Even if you mute yourself in the call,
  the recording can include your voice and nearby conversations.**
- **Other audio:** Aria can mistake a [video](./transcribe-system-audio.md)
  or other audio for a call. While checking, it holds up to 10 minutes of
  microphone audio in memory. If it finds no call, it discards that audio.
- **Saved audio:** Recordings stay encrypted on your Mac. By default, Aria
  deletes the audio when the transcript is ready. If transcription fails,
  the audio stays for at least 7 days. To change how long recordings stay
  on your Mac, look for **Keep transcription audio** in the
  [search bar](./search-bar.md#change-a-setting).
- **Call notes:** By default, your [assistant](#chats) receives the transcript
  to write a note. It may use a cloud service. You can
  [cancel a single note](./transcribe-calls.md#after-the-call). To stop all
  automatic notes, including pending ones, choose **Nothing** in
  [call settings](./transcribe-calls.md#settings).

## Text cleanup {#text-cleanup-with-a-local-model}

When **Clean up text** uses a [local model](./cleanup.md#use-a-local-model),
Aria sends the finished text to a server on your computer using only a
loopback address. That server decides where the text goes next. A proxy
or cloud model sends it off your computer.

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

- **Clipboard:** Apps and clipboard managers can read text you copy. They can
  also read text Aria pastes through the clipboard on Linux or into a Mac
  terminal. On both platforms, clipboard managers may ignore Aria's request
  to skip that text.
- **Key presses:** Aria watches for its shortcuts. On a Mac, it also checks
  for **Return**, **Esc**, and edits during dictation. It never records or
  logs what you type.
- **Linux keyboard access:** The [udev rule](./permissions.md#on-linux) for the
  Aria key lets every program you run read every key and send input.
- **Focused text fields on a Mac:** Aria reads text beside the cursor for
  spacing, streaming, and inline previews. To [undo](./macos.md#cancel-with-esc)
  a dictation, it reads the text it typed. In a terminal, it also reads the
  screen and sometimes the scrollback. It skips password fields and never
  saves or logs what it reads.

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
- **History and deletion:** With history on, chats stay on your computer for
  up to 30 days. Your assistant keeps its own records even if you clear
  history or delete a chat or transcript.
- **Prompts in chat:** Your first message includes the prompt's instructions.
  The prompt doesn't change which project files your assistant can read.
- **Chats from history:** Your assistant receives the entry's text. A copy
  stays in the chat. If a transcript changes, your next question includes
  the updated text. Deleting a transcript also removes its chats. For other
  entries, the copy stays until you delete the chat.

## Prompts

[Prompts](./prompts.md) send your words and the prompt's instructions to your
assistant, as [chats](#chats) do. Running a prompt on a history entry sends that
entry's text, such as a whole transcript.

- **Access:** Outside [chats](#chats), Aria runs prompts without your project,
  earlier chats, or Memory. It asks your assistant to turn off tools for
  reading files, searching the web, and running commands.

- **History:** With history on, each entry keeps its prompt results.
  Deleting the entry removes its results. Aria never saves prompt
  recordings in history.

## Memory

[Memory](./memory.md) is off by default.

- **What it sends:** When on, Memory saves requests you speak in your own voice
  and sends that text to Claude, even from **Local Provider** chats.
- **Storage and deletion:** Memory lives in `~/.aria/memory/` (or `memory.dir`),
  readable only by you and administrators. Aria deletes a saved request once
  it's both 30 days old and checked for facts. Facts and learned words stay
  until you run `aria memory clear`, even with Memory off.

## Usage stats

Aria counts the words you dictate and the questions your assistant answers.
It also tracks how long you dictate and how much audio you transcribe.
Your stats contain only daily totals, never text, audio, or app names.

- **Turning stats off:** In **Settings → Privacy → Stats**, turn off
  **Keep usage stats** to stop counting and hide your totals. Until you
  change **Keep usage stats**, it follows **Save history**.
- **Deletion:** Your totals stay until you reset them, even if you clear
  history. Click **Reset…** in **Settings → Privacy → Stats** or run
  `aria stats reset`. Your history stays.

## Updates

About twice a day, the Mac app checks GitHub for a release. GitHub sees what any
download shows, such as your IP address and app version. To stop it, turn off
**Automatically check for updates** in **Settings → About**.

## Files and folders

| Data | On a Mac | On Linux |
|---|---|---|
| Aria history, with its audio | Encrypted | Not encrypted |
| Usage stats | Encrypted | Not encrypted |
| Memory | Encrypted, except `profile.md` | Not encrypted |
| Transcript files | Not encrypted | Not encrypted |
| Call and video recordings | Encrypted | Not on Linux |
| Pairing keys | In your Keychain | Unencrypted `.key` files |

- **Encryption limits:** On a Mac, Aria stores encryption and pairing keys in
  your default Keychain. On Linux, only your account can read `.key` files.
  Encryption protects files on disk, not your logged-in account, and deletion
  isn't secure erasure.
- **Settings:** `~/.aria/settings.toml` holds no recordings, transcripts, or
  credentials. Only you and administrators can read it. A paired phone can
  change only language, output, delivery, voice filtering, project vocabulary,
  and history settings.
- **Transcripts:** [Text files](./transcribe-system-audio.md#transcript-files)
  never expire. If history is off or full, they stay in `~/.aria/unsaved`
  until you save or discard them. Your Mac also stores an encrypted copy and
  search index. [Deleting a transcript](./history.md#delete-history) in Aria
  removes the file, copy, and search results.
- **[Project vocabulary](./project-spellings.md):** By default, Aria reads
  text files in your project. It skips `.gitignore` matches, `.env*` files
  and common key files, but it can't detect every secret. The word list
  stays in memory. Names you dictate can appear in saved history or go to
  [text cleanup](#text-cleanup-with-a-local-model).
- **Voice profiles:** A voice profile can identify you. It stays in your home
  folder, so backups such as Time Machine include it.
