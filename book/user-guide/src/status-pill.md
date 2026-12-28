{{#title Read the Aria status pill - Aria User Guide}}

# Status pill

Available on Mac.

While you dictate or ask, a small pill at the bottom of the screen shows what's
happening. Its color tells the state:

- **Red:** recording.
- **Amber:** working.
- **Mint:** done.
- **Gray:** stopped short, such as with no text field.
- **White exclamation point:** something went wrong.

If the pill is too transparent, turn off **Glass status pill and search bar**
in **Settings → General**.

## While you dictate

| The pill | What it means |
|---|---|
| <aria-pill state="recording" clock="4"></aria-pill> | Recording. The clock shows how long. |
| <aria-pill state="recording" device="iphone" clock="4"></aria-pill> | Your [iPhone](./connect-devices.md) is recording. |
| <aria-pill state="recording" device="applewatch" clock="4"></aria-pill> | Your Apple Watch is recording. |
| <aria-pill state="recording" app="notes" clock="4"></aria-pill> | You left the text field, or selected text in it. Typing resumes when you return or clear the selection. |
| <aria-pill state="recording" names="ready" clock="4"></aria-pill> | The blue line means your [project vocabulary](./project-spellings.md) is in use. |
| <aria-pill state="recording" quiet clock="4"></aria-pill> | Your microphone is [too quiet](./troubleshooting.md#too-quiet). Recording goes on. |
| <aria-pill state="transcribing"></aria-pill> | Turning your speech into text. |
| <aria-pill state="typing"></aria-pill> | Typing into the app. |

## When it's done

| The pill | What it means |
|---|---|
| <aria-pill state="done" words="12"></aria-pill> | Typed 12 words. |
| <aria-pill state="copied" words="12"></aria-pill> | Copied the words. Press **⌘V** to paste them. |
| <aria-pill state="history" words="12"></aria-pill> | You were away when it ended. The words are in [history](./history.md). |
| <aria-pill state="not-typed" words="12"></aria-pill> | You were away when it ended, and **Save history** is off. |
| <aria-pill state="interrupted"></aria-pill> | Another field became active, so typing stopped. |
| <aria-pill state="no-field"></aria-pill> | No text field to type into. |
| <aria-pill state="excluded" app-name="Notes"></aria-pill> | You turned Aria off in that app. |
| <aria-pill state="return-dropped" words="12"></aria-pill> | Typed your words, but couldn't press **Return**. |
| <aria-pill state="canceled"></aria-pill> | You canceled the dictation. |
| <aria-pill state="undone"></aria-pill> | You [held **Esc**](./macos.md#cancel-with-esc) and removed what Aria typed. |
| <aria-pill state="undo-refused"></aria-pill> | You held **Esc**, but Aria may not have removed all the text. |
| <aria-pill state="no-speech"></aria-pill> | Aria didn't hear any speech. |

## When you transcribe a call

Look for the [call](./transcribe-calls.md) pill at the top right of your
screen. It shows how long you've been recording and lets you open the note
afterward.

| The pill | What it means |
|---|---|
| <aria-pill state="call-offer"></aria-pill> | Click **Transcribe** to start recording. |
| <aria-pill state="call" clock="688"></aria-pill> | Recording. Click the waveform to read along or the square to stop. |
| <aria-pill state="call-finishing"></aria-pill> | Finishing the transcript on your Mac. |
| <aria-pill state="call-writing"></aria-pill> | Click the square within 5 seconds to [cancel the note](./transcribe-calls.md#after-the-call) before your assistant receives the transcript. |
| <aria-pill state="call-ready"></aria-pill> | Click **Open** to read the note. |
| <aria-pill state="call-empty"></aria-pill> | Aria couldn't make out any words, or you deleted them all. |

If you see **can't hear your Mac** or **can't hear you**, the transcript
misses that side of the call until the audio returns.

If the pill says **waiting · Low Power Mode**, turn off **Low Power Mode**
so your Mac can finish the transcript.

## When you ask

| The pill | What it means |
|---|---|
| <aria-pill state="recording" glow clock="3"></aria-pill> | The mint glow means it's an ask, not a dictation. |
| <aria-pill state="asking" step="reading" glow clock="6"></aria-pill> | Thinking, reading, or searching. |
| <aria-pill state="replied" glow></aria-pill> | Replied. If it says **copied**, the reply is on the clipboard. |
| <aria-pill state="no-reply"></aria-pill> | No reply came back. |
| <aria-pill state="failed" message="check chat"></aria-pill> | Check for a reply before asking again. |

If Aria can't record or send your question, click Aria in the menu bar for help.

When a [prompt](./prompts.md) runs, its name comes first, as in **Polish ·
typing**.

The pill fades after a few seconds. It stays longer when you have something to
do, such as paste copied words, or on an error.

Next, find past dictations in the [search bar](./search-bar.md).
