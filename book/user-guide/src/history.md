{{#title Find, reuse, and delete dictation history - Aria User Guide}}

# History

Find, reuse, or delete dictations, [transcripts](./transcribe-calls.md),
and [chats](./chat.md). **Aria stores this text on your computer.** On your
Mac, open the [search bar](./search-bar.md). On Linux,
[use a terminal](#use-a-terminal).

## What history keeps {#saving}

Saving is on by default. To turn it off, use **Settings → Privacy → Save
history**, or run:

```sh
aria settings set history.enabled off
```

Existing entries stay until you delete them or they expire. Your assistant
may still [save its own chats](./privacy.md#chats).

| Kept | For |
|---|---|
| Dictations | Up to 30 days, at most 1,000 or 8 MiB of text |
| Chats | Up to 30 days, at most 500 or 8 MiB of text |
| Transcripts | Until you delete them, up to 10,000 |
| Audio of failed dictations | 24 hours, 128 MiB in all |

Past a limit, the oldest dictations and chats go first. History skips a
dictation if you cancel it or Aria detects no speech.

## Find an entry

Open the search bar and type a few words you remember.

- To narrow your search to call and video transcripts, click the waveform.
  Search covers the full text. A new transcript can take a minute to appear.
- For a question you dictated and sent, look under **Chats**, even if the
  assistant didn't reply.

Select an entry and press **⌘↩** to read it or **Return** to type it.
For text over 64 KiB, use **⌘C** instead of **Return**. For a chat, **⌘C**
copies the reply.

To find a transcript on disk, select it, press **⌘K**, and choose
**Show in Finder**.

## Dictate into history

To save a dictation without typing it, open the search bar and choose **New
Dictation**. Speak, then tap the Aria key to stop. This needs **Save history**
on.

## Run a prompt

Select an entry and press **⇥**, as [the search bar](./search-bar.md) shows.
**Esc** cancels the run. Closing the search bar lets it finish.

While **Save history** is on, each result stays under its entry. An entry with
results shows a chevron. Press **→** to show them and **←** to hide them. An
entry keeps its 20 newest results. Search doesn't cover results.

## Transcribe again {#retry}

If an entry still has its recording, open it and click **Transcribe Again**. The
new text replaces the old, without typing or copying. If it fails, the old text
stays.

Transcribing again runs where dictation runs now, on your computer or
[your server](./server.md). With project vocabulary on, it needs the dictation's
project folder. If that folder is gone, turn project vocabulary off.

By default, history keeps audio only for failed dictations, and transcribing
again deletes it once it works. **A kept recording can include background speech
and voices left out of the text.** To keep audio for saved dictations, turn on
**Settings → Privacy → Keep audio for 24 hours**, or run:

```sh
aria settings set history.keep_audio on
```

**Keep audio for 24 hours** needs **Save history** on, and the 128 MiB limit
still applies. Turning it off keeps recordings you already have until they
expire.

## Delete history

**Deleting a transcript removes its file, audio, note, prompt results, and
chats.** Deleting a chat removes its questions, replies, and prompt results.

Wait for transcription to stop before deleting the current transcript or
clearing history.

- For one entry, select it and press **⌘⌫**.
- For all entries, type “clear” in the search bar and choose **Clear All
  History…**.

Clearing history leaves clipboard copies, your assistant's records, and
transcripts outside history. Chat names can remain unless the chat was about
a transcript. Deletion isn't secure erasure and can't remove backups.

## Use a terminal

To find an entry's ID, run:

```sh
aria history list
```

**You can't undo clearing history.** To delete all entries, run:

```sh
aria history clear
```

To clear one section, add `--section` with `dictation`, `transcription`, or
`chat`. See [all history commands](./cli.md#history).
