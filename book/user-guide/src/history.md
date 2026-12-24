{{#title Find, reuse, and delete dictation history - Aria User Guide}}

# History

Find, reuse, or delete dictations, [transcripts](./transcribe-system-audio.md),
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

Your Mac skips dictations typed entirely into Aria if it's still in front
when dictation ends. If you switch apps sooner, History may keep the text.
With **Save history** on, chats keep sent questions even without a reply.

For dictations from your iPhone or Watch, deleting a chat on your Mac
doesn't delete the text from Recents on your iPhone.

## Find an entry

Open the search bar and type. Text over 64 KiB is too long to type with
**Return**, so copy it with **⌘C**. For a chat, copy takes the reply.

Search covers only a transcript's first 1 KiB. To find the file with the whole
text, select the entry, press **⌘K**, and choose **Show in Finder**.

## Dictate into history

To save a dictation without typing it, open the search bar and choose **New
Dictation**. Speak, then tap the Aria key to stop. This needs **Save history**
on.

## Run a prompt

Select an entry and press **⇥**. **Esc** cancels the run. Closing the
[search bar](./search-bar.md) lets it finish.

Press **→** to show saved results under an entry and **←** to hide them.
With **Save history** on, Aria keeps up to 20 results per entry and 8 MiB
across all entries. Search doesn't cover results.

## Transcribe again {#retry}

If an entry still has its recording, open it and click **Transcribe Again**. The
new text replaces the old, without typing or copying. If it fails, the old text
stays.

Transcribing again runs where dictation runs now, on your computer or
[your server](./server.md). With project vocabulary on, it needs the dictation's
project folder. If that folder is gone, turn project vocabulary off.

By default, history keeps audio only for failed dictations, and transcribing
again deletes it once it works. **A kept recording can include background speech
and voices left out of the text.** To keep audio for saved dictations for up
to 24 hours, turn on **Settings → Privacy → Keep audio for 24 hours**, or run:

```sh
aria settings set history.keep_audio on
```

**Keep audio for 24 hours** needs **Save history** on, and the 128 MiB limit
still applies. Turning it off keeps recordings you already have until they
expire.

## Delete history

To delete an entry, open it and click **Delete…**, or press **⌘⌫**. For a chat,
the button is **Delete Chat…**. Deleting a chat removes its questions, replies,
and prompt results, but not your assistant's own records.

To delete everything, type “clear” in the search bar and choose **Clear All
History…**.

Deleting a transcript's entry also deletes its file. Clearing doesn't remove
clipboard copies, your assistant's records, chat names, or transcript files
history doesn't list. Deletion isn't secure erasure and can't remove backups.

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
