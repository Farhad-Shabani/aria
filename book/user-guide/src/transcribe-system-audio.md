{{#title Transcribe system audio on your Mac - Aria User Guide}}

# Mac Audio

Available on Mac.

Write down what your Mac plays, such as a meeting or a video, with a label for
each speaker. Aria records your Mac's audio, not your microphone.

**Aria saves each transcript as a plain text file, which it doesn't encrypt.**
Delete transcripts you no longer need.

## Transcribe a meeting

1. Start the audio you want to transcribe.
2. Open [the search bar](./search-bar.md) and choose **Transcribe System
   Audio**.
3. If macOS asks, allow Aria to record your Mac's audio.

Aria then shows the live transcript. To return to it later, choose **Live
Transcript** in the search bar. While it runs, the Aria menu in the menu bar
shows **Transcribing your Mac's audio**.

<aria-window view="live" label="The Live Transcript page. Each line has a time, a speaker label where a new speaker starts, and the words. The footer shows the transcript file it saves to, Copy, and Stop."></aria-window>

To stop, click the stop button beside **Transcribing your Mac's audio** in the
menu bar menu. After 15 minutes without speech, transcription stops on its own,
even before the first word.

## Transcript files

With history on, Aria saves each transcript in `~/.aria/transcripts`, and
[history](./history.md) lists it as soon as it starts. It stays until you delete
it. Deleting its entry, or clearing history, deletes its file.

Don't move or edit the files there. To keep a copy, choose **Show in Finder** on
the transcript's history entry, then copy the file.

With history off, or once history holds 10,000 transcripts, a transcript waits
unsaved. When it ends, Aria lists it as **Unsaved Transcript**:

- **Save…** (**⌘S**) saves it as your own file, outside `~/.aria`. History
  doesn't list it.
- **Discard…** deletes it, once you confirm.

## Use a terminal

To start and watch the text as it arrives:

```sh
aria transcribe start --follow
```

The terminal prints `transcribing ->` and the file's path, then the text.
**Ctrl-C stops the display, not the transcription.** To stop it, run `aria
transcribe stop`. To watch again, run `aria transcribe follow`.

To write to a file of your own:

```sh
aria transcribe start --output "$PWD/meeting.txt"
```

If the file exists, Aria adds to its end. History never lists this file, and
Aria never moves or deletes it. Run one transcription at a time.

## Speakers and model

Speaker labels need the **Speaker recognition** model. Without it, the live
transcript says **Speakers aren't labeled**. Click **Download Speaker
Recognition…** there, or run `aria models download speaker`. To label speakers
by name, add [voice profiles](./speaker-verification.md).

A live transcript line gets its speaker label within 12 seconds of audio, and
keeps it. `aria transcribe follow` prints a first guess instead, so the saved
transcript may differ.

Transcription uses your [speech model](./speech-model.md) if that model types as
you speak and runs on your Mac. Otherwise, it uses Parakeet. Without Parakeet,
you can use Moonshine for English audio:

1. Download it:

   ```sh
   aria models download moonshine
   ```

2. Add this section to your settings file, or edit its `[transcription]` section
   if it has one:

   ```toml
   [transcription]
   backend = "moonshine"
   model = "~/.aria/models/moonshine/base"
   ```

3. Run `aria settings check`. The next transcription uses the model, with no
   restart.

If transcription won't start, see
[Transcription fails](./troubleshooting.md#transcription-fails). Next, have Aria
[read text aloud](./tts.md).
