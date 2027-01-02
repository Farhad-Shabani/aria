{{#title Transcribe what your Mac plays - Aria User Guide}}

# Videos and other audio

Available on Mac.

Read along with a recorded meeting, a webinar, or any other video. Aria
records what your Mac plays. **If it detects a [call](./transcribe-calls.md),
it can also record your microphone.**

## Transcribe a video

1. Play the video on your Mac.
2. In the [search bar](./search-bar.md), choose **Transcribe**.
3. If macOS asks, allow Aria to record your Mac's audio.

Click the pill at the top right to
[follow the transcript](./transcribe-calls.md#during-the-call).
Aria marks gaps in the audio, such as **[3 seconds of audio missing]**.

Click the square when the video ends. If you leave it running, the
recording stops after 15 minutes without speech.

## Find the transcript later {#transcript-files}

With **Save history** on, the transcript appears in [History](./history.md)
as soon as you start recording. To find it later, type a few words from the
video in the search bar. Select the transcript and press **⌘↩**.

**The transcript is an unencrypted text file.** Its default folder is
`~/.aria/transcripts`. To edit the text in another app,
[show the file in Finder](./history.md#find-an-entry) and make a copy.
Leave the original in place. [Deleting the entry](./history.md#delete-history)
also deletes the original.

Aria keeps an encrypted [audio recording](./privacy.md#calls) on your Mac
to finish the transcript after a restart. If the pill says **text only**
or **not recording you**, you get the transcript without the audio.

### Save a transcript outside history

If **Save history** is off or history is full, open **Actions** (**⌘K**)
in the transcript after you stop recording. Later, choose
**Unsaved Transcript** in the search bar.

- **Save…** lets you choose a file outside `~/.aria`. History doesn't list it.
- **Discard…** deletes the file and any saved audio after you confirm.

## Use a terminal

To read along in a terminal as the video plays, run:

```sh
aria transcribe start --follow
```

The terminal prints the file's path, then the text. **Ctrl-C stops the
display, not the recording.** Run `aria transcribe follow` to read along
again or `aria transcribe stop` to end the recording.

For a [live call](./transcribe-calls.md), replace `--follow` with
`--interactive` to record both sides. If Aria can't tell when the call ends,
it asks you in the terminal.

To choose where the transcript goes instead of saving it in history, run:

```sh
aria transcribe start --output "$PWD/meeting.txt"
```

If the file exists, Aria adds the transcript at the end. It never moves or
deletes your file. Stop the current transcription before you start another.

## Choose a language or model {#speakers-and-model}

Whether you start in the app or the terminal, Aria detects the language by
default. To choose French, for example:

```sh
aria settings set transcription.language fr
```

By default, calls and videos use your [speech model](./speech-model.md) if
it runs on your Mac, types as you speak, and can write the language you set.
Otherwise, they use Parakeet.

If you dictate with **TinyASR**, set `transcription.language` to `fa` to use
it for Persian calls and videos.

For English audio, you can choose Moonshine instead:

1. Download it:

   ```sh
   aria models download moonshine
   ```

2. In your [settings file](./settings.md#edit-the-file), add or edit this
   section:

   ```toml
   [transcription]
   backend = "moonshine"
   language = "en"
   model = "~/.aria/models/moonshine/base"
   ```

3. Run `aria settings check`. The next transcription uses Moonshine.

To label speakers, download the separate **Speaker recognition** model:

```sh
aria models download speaker
```

Speaker labels may change as your Mac finishes the transcript. To see names
instead of numbers, add [voice profiles](./speaker-verification.md).

If transcription won't start, see
[Transcription fails](./troubleshooting.md#transcription-fails).
