{{#title Transcribe a call on your Mac - Aria User Guide}}

# Calls

Available on Mac.

Read a live transcript of both sides of a call. Aria
[records](./privacy.md#calls) what your Mac plays and what your microphone
picks up.

By default, Aria sends the transcript to your
[assistant](./chat.md#before-you-start) after the call. **Your assistant
may use a cloud service to write a note summarizing the call.**

If you only want the transcript, open [call settings](#settings) before
recording. Set **After a call, run** to **Nothing**.

## Transcribe a call

When you join a Zoom call, look for this pill at the top right of your
screen:

<aria-pill state="call-offer"></aria-pill>

The offer alone doesn't start a recording. **Aria doesn't notify the other
participants.** Once everyone agrees to the recording, click **Transcribe**.

If you miss the offer, click Aria in the [menu bar](./menu-bar.md).
Choose **Transcribe** followed by the call's name.

## Follow the conversation {#during-the-call}

**If you share your whole screen, others can see the open transcript.** It
stays on top of other apps until you return to the pill.

When the timer starts, click the pill to read along beside your call. For
larger text in the middle of your screen, select the call in the
[search bar](./search-bar.md) and press **Return**. Double-click the top of
the transcript to switch between the two.

To copy one line, click it and press **⌘C**. Press **Esc** to follow the call
again. Check the microphone at the bottom of the transcript.

**Muting yourself in the call doesn't mute Aria.** Press **⌘K** to
choose what to record:

| If you want to | Choose |
|---|---|
| Pause both sides | **Pause**, then **Continue** when you're ready |
| Record only the other side from now on | **Leave Out Your Microphone** |
| Remove your side of the call so far | **Delete What You Said So Far…** |

**Deleting your words also deletes the call's notes, prompt results, and
chats.** You can't undo it.

### Hide the pill during a call

1. If the transcript is open, click the up arrow to return to the pill.
2. Drag the pill past the right edge of your screen.

Recording continues with only a narrow strip in view. Point at the strip to
bring the pill back. It also returns when a question needs your attention.

**If you share your whole screen, others can see the pill when it returns.**

## Stop recording

Click the square to stop early. Otherwise, recording stops when Aria detects
the end of the call or you quit the app.

If the pill asks **Is the call over?**, recording continues while you
decide. Choose **Stop** or **Continue**.

If another call starts or your Mac wakes up, recording pauses instead.
It stops after 15 minutes without an answer.

## Read or cancel the note {#after-the-call}

You can still skip the note while your Mac finishes the transcript.
Click the pill, press **⌘K**, and choose **Don't Write a Note**.

When your assistant's name appears, you have **5 seconds** before Aria
sends the transcript. Click the square during that time to cancel.

<aria-pill state="call-writing"></aria-pill>

Click **Open** to read the note. If you skipped it, the transcript opens
instead.

## Check who said what {#name-the-speakers}

In this Zoom call, the team agreed to ship on Monday.

<aria-window view="call"
  label="Zoom note: ship Monday and send Maya the signing key."></aria-window>

Click the waveform to open **Transcript** and see who proposed Monday.
If Maya appears as **Speaker 1**, click the label and type her name.
Press **Return** to update all her lines in this transcript.
To see **You** beside your own lines,
[set up your voice](./speaker-verification.md).

## Ask about a call

1. Click **Ask** to open the call in the [search bar](./search-bar.md).
2. Type “What did I promise Maya?”
3. Press **Return** to send your question and transcript to your assistant.

If the transcript is too long, open **Note** and ask about it instead.

To return to the conversation later,
[find the transcript](./history.md#find-an-entry) and press **⌘↩**.

## Change call settings {#settings}

In **Settings → Privacy → Calls**:

- Turn **Offer to transcribe calls** on or off. For one app, use
  [**Settings → Apps**](./macos.md#per-app-settings).
- For **After a call, run**, choose **Note**, a [prompt](./prompts.md), or
  **Nothing**. Automatic notes and prompts need **Save history** on.

If you missed a meeting, you can
[transcribe the recording](./transcribe-system-audio.md).
