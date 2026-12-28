{{#title Set up voice profiles on Mac - Aria User Guide}}

# Voice profiles

Available on Mac.

A voice profile learns your voice, so dictation can skip people talking near
you. Profiles also [name speakers](./transcribe-calls.md#name-the-speakers)
in transcripts.

**A voice profile helps pick voices. It doesn't prove who's speaking.** Short
replies from other people can still get through, and some of your words can be
missed. A profile stays on your Mac, as numbers that describe the voice.

## Set up your voice

If **Speakers** shows a **Speaker recognition** download, download it first.

1. Open **Settings → Recognition** and click **Set Up…** under **Speakers**.
2. Enter your name and click **Start**.
3. Read each sentence aloud, then pause. The pause moves you to the next one.

A voice you add while there's no owner becomes the owner. **Only type my voice**
types only the owner's words. Allow the microphone if macOS asks.

## Type only your voice

Setting up a voice doesn't turn on **Only type my voice**. Turn it on in
**Settings → Recognition**, or run:

```sh
aria settings set dictation.own_voice_only on
```

You should see the status pill's waves stay red until it's clear who's speaking.
Then they brighten for your voice and fade for other voices.

When there's too little speech to tell, Aria types the words anyway. Without an
owner, dictation fails rather than type every voice. A recording kept for
[transcribing again](./history.md#retry) still holds every voice.

## Add speakers

Click **Add Voice…** to add a guest, such as a colleague. A guest's words aren't
typed while **Only type my voice** is on, but transcripts show their name. Other
voices get numbers, such as Speaker 1.

Each voice in **Settings → Recognition** has a menu. Choose **Make Owner** to
swap owners, **Set Up Again…** to record a voice again, or **Remove…** to delete
it.

## Use a terminal

To set up an owner named `alex`:

```sh
aria speaker enroll alex --role owner
```

It asks for five sentences by default, and checks that they agree before saving.
You should see `alex` in `aria speaker list`.

| Command | Does |
|---|---|
| `aria speaker enroll sam --role guest` | Adds a guest |
| `aria speaker owner sam` | Makes `sam` the owner, and the old owner a guest |
| `aria speaker enroll alex --replace` | Records `alex` again. The role stays |
| `aria speaker remove sam` | Removes a voice |

If setup fails, run `aria doctor` to check the speaker model, then see
[Troubleshooting](./troubleshooting.md). Next, run the speech model on your own
[speech server](./server.md).
