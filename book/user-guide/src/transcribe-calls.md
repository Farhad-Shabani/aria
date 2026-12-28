{{#title Transcribe a call on your Mac - Aria User Guide}}

# Calls

Available on Mac.

Read a live transcript of both sides of a call. Aria
[records](./privacy.md#calls) what your Mac plays and what your microphone
picks up.

By default, Aria sends the transcript to your
[assistant](./chat.md#before-you-start) after the call. **Your assistant
may use a cloud service to write the call note.**

For just the transcript, set [**After a call, run**](#settings) to
**Nothing** before recording.

## Transcribe a call

When you join a Zoom call, look for this pill at the top right:

<aria-pill state="call-offer"></aria-pill>

**Aria doesn't notify other participants.** Once everyone agrees to the
recording, click **Transcribe** to start.

If you miss the offer, click Aria in the [menu bar](./menu-bar.md).
Choose **Transcribe** followed by the call's name.

## Follow the conversation {#during-the-call}

**If you share your whole screen, others can see the transcript and pill.**

Click the timer to read along. The transcript stays above other apps.
For larger text, select the call in the [search bar](./search-bar.md) and
press **Return**. Double-click the top bar to switch sizes.

Click a line and press **⌘C** to copy it. Press **Esc** to follow new lines
again.

**Muting yourself in the call doesn't mute Aria.** Check the microphone
below the transcript. Press **⌘K** for recording options:

| If you want to | Choose |
|---|---|
| Pause both sides | **Pause**, then **Continue** to resume |
| Stop recording your microphone | **Leave Out Your Microphone** |
| Remove your words so far | **Delete What You Said So Far…** |

**Deleting your words also deletes the call's notes, prompt results, and
chats.** You can't undo it.

### Hide the pill during a call

1. If the transcript is open, click the up arrow.
2. Drag the pill past the right edge of your screen.

Recording continues. Point at the remaining strip to bring the pill back.
It also returns when Aria asks a question.

## Stop recording

Click the square to stop early. Otherwise, recording stops when Aria detects
the end of the call or you quit the app.

If the pill asks **Is the call over?**, Aria keeps recording.
Choose **Stop** or **Continue**.

If another call starts or your Mac wakes up, recording pauses instead.
It stops after 15 minutes without an answer.

## Read or cancel the note {#after-the-call}

While Aria finishes the transcript, click the pill, press **⌘K**, and
choose **Don't Write a Note**.

When your assistant's name appears, you have **5 seconds** before Aria
sends the transcript. Click the square during that time to cancel.

<aria-pill state="call-writing"></aria-pill>

Click **Open** to read the note or, if you skipped it, the
[transcript](./transcribe-system-audio.md#transcript-files).

## Check who said what {#name-the-speakers}

<aria-window view="call"
  label="Zoom note: ship Monday and send Maya the signing key."></aria-window>

To see who suggested shipping on Monday, click the waveform for **Transcript**.
If **Speaker 1** is Maya, click the label and type her name.
Press **Return** to rename her throughout this transcript.
To label your lines **You**, [set up your voice](./speaker-verification.md).

## Ask about a call

1. Click **Ask**.
2. Type “What did I promise Maya?”
3. Press **Return** to send your question and transcript to your assistant.

If the transcript is too long, open **Note** and ask about it instead.

To resume, [find the transcript](./history.md#find-an-entry) and press **⌘↩**.

## Change call settings {#settings}

In **Settings → Privacy → Calls**:

- Turn **Offer to transcribe calls** on or off. For one app, use
  [**Settings → Apps**](./macos.md#per-app-settings).
- For **After a call, run**, choose **Note**, a [prompt](./prompts.md), or
  **Nothing**. Automatic notes and prompts need **Save history** on.

If you missed a meeting, you can
[transcribe the recording](./transcribe-system-audio.md).
