{{#title Find, reuse, and delete dictation history - Aria User Guide}}

# History

History keeps your dictations, [transcripts](./transcribe-system-audio.md), and
[chats](./chat.md), so you can find, reuse, or delete them. On a Mac, browse it
in the [search bar](./search-bar.md). On Linux,
[use a terminal](#use-a-terminal).

**History stores your text on your computer.** You can turn it off or delete
entries. [Privacy](./privacy.md) lists the other places your text can go.

## What history keeps {#saving}

Saving is on by default. To turn it off, use **Settings → Privacy → Save
history**, or run:

```sh
aria settings set history.enabled off
```

That stops Aria from saving new entries. Existing entries stay until you delete
them or they expire. [Assistants such as Antigravity](./privacy.md#chats) can
still save chats for follow-up questions.

| Kept | For |
|---|---|
| Dictations | Up to 30 days, at most 1,000 or 8 MiB of text |
| Chats | Up to 30 days, at most 500 or 8 MiB of text |
| Transcripts | Until you delete them, up to 10,000 |
| Audio of failed dictations | 24 hours, 128 MiB in all |

Past a limit, the oldest dictations and chats go first. History skips canceled
dictations, and dictations that end with no text.

## Find an entry

Open the search bar and type. Text over 64 KiB is too long to type with
**Return**, so copy it with **⌘C**. For a chat, copy takes the reply.

Search covers only a transcript's first 1 KiB. Its file holds the whole text. To
find the file, select the entry, press **⌘K**, and choose **Show in Finder**.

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
and voices left out of the text.** To keep every recording for 24 hours, turn on
**Settings → Privacy → Keep audio for 24 hours**, or run:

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

Every command takes an entry's ID from `aria history list`:

| Command | Does |
|---|---|
| `aria history list` | Lists entries. Add `--section`, `--query TEXT`, or `--json` |
| `aria history show 42` | Prints its text, or a long transcript's start and file path |
| `aria history results 42` | Prints its prompt results |
| `aria history rename 42 NAME` | Names it. Leave out `NAME` to clear it |
| `aria history retry 42` | Transcribes its recording again |
| `aria history delete 42` | Deletes it, its results, and its recording |
| `aria history chat show NAME` | Prints a whole chat. Also `rename` and `delete` |

To delete everything:

```sh
aria history clear
```

`delete` and `clear` ask you to confirm. In a script, add `--yes`. To clear one
section, add `--section` with `dictation`, `transcription`, or `chat`. Clearing
can't be undone.

Next, see what's in [the menu bar](./menu-bar.md).
