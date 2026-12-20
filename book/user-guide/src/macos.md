{{#title Dictate into any app with the Aria key - Aria User Guide}}

# Any app

Tap the Aria key in any app, speak, and Aria types your words at the cursor.
Finish [setup](./quick-start.md) first.

## Dictate a sentence

1. Click where you want the text, such as a new note.
2. Tap right Option (Mac) or right Alt (Linux), and say a sentence.
3. Tap the key again to stop.

On a Mac, you should see your words appear as you speak. Faint words (the inline
preview) aren't typed yet and may still change. On Linux, the words arrive once
you stop. Either way, keep the field in front until they do.

## Tap or hold

You can also hold the Aria key while you speak, and let go to stop. Recording
starts half a second into the hold, but you can talk at once. **Keep microphone
open**, on by default, keeps the second before recording starts. Another key or
a click during the hold can cancel the recording. Option shortcuts in other apps
keep working.

If you forget to stop, recording ends after 10 seconds without speech, by
default. On a Mac, change this with **Auto-stop** in **Settings → Dictation**.
To use **Fn** as the Aria key, see
[Change a shortcut](./settings.md#change-a-shortcut).

## Send with Return <kbd class="keycap" aria-hidden="true">↩</kbd> {#send-with-return}

On a Mac, press **Return** while you dictate. Aria stops, types the rest, and
presses **Return** for you. In a chat app, that sends the message.

If it can't type the rest into the same field, it skips the **Return**, and the
status pill says **return not sent**. With **Output** set to **Copy to the
clipboard**, **Return** goes to the app as usual. To keep **Return** for the
app, turn off **Return sends** in **Settings → Dictation**.

## Cancel with Esc <kbd class="keycap" aria-hidden="true">esc</kbd> {#cancel-with-esc}

On a Mac, press **Esc** to cancel a dictation from the Aria key or
[wake word](./wake-word.md), a [prompt](./prompts.md), or an [ask](./chat.md)
while you speak it. Nothing more types in, and text already typed stays. The app
you're in doesn't receive that **Esc**.

To remove the words Aria has typed, **hold Esc for 0.6 seconds** while dictating.
Aria cancels as soon as you press **Esc**. Release it sooner to keep the words.

Undo works in the original native Mac text field or a pinned tmux pane, with the
cursor right after the words. If you edit the text, leave the target, or finish
dictating, Aria leaves the words in place.

After a hold, the [status pill](./status-pill.md) shows **undone** or
**couldn't undo**. In web editors and terminals without a pinned tmux pane, holding
**Esc** cancels dictation and leaves the words in place.

## Output and delivery

On a Mac, **Settings → Dictation** sets when and how your words arrive:

| Setting | Choice | Does |
|---|---|---|
| **Deliver** | **While speaking** | Types each part as you finish saying it |
| | **After recording stops** | Types the whole text when you stop |
| **Output** | **Insert at the cursor** | Types the text |
| | **Insert, or copy if that fails** | Copies the text when no field takes it |
| | **Insert, then press Return** | Types the text and sends it |
| | **Copy to the clipboard** | Copies the whole text when you stop |

Typing works only in a text field or a document, never a list, a button, or a
password field. On a web page, it works only in a text field.

When Aria recognizes a browser address bar, it skips the automatic **Return**.
Check the browser’s suggestion before you press **Return**.

With **While speaking**, typing waits if you leave the field or switch apps, and
resumes once you're back. With **After recording stops** or **Insert, then press
Return**, it gives up instead. The [status pill](./status-pill.md) says where
the words went.

With **While speaking**, you can type, delete, or click in the field while you
dictate. Aria types your next words at your cursor, and waits while text is
selected.

Faint words show only with **While speaking**, in apps that report their cursor.
With [**Only type my voice**](./speaker-verification.md) on, they wait for your
voice. To hide them, turn off **Show inline preview** in **Settings → General**.
To read along in a panel, turn on **Show captions**.

## Per-app settings

On a Mac, **Settings → Apps** gives an app its own **Output** and **Deliver**.
Click **+**, choose the app, then choose its settings.

<aria-settings pane="apps"></aria-settings>

An app's settings apply when it's in front as dictation starts. A flag such as
`aria dictate --mode copy` still wins.

To keep Aria out of an app, turn off the switch at the top of its page. While
that app is in front, dictation won't start, type, or copy, even from your
iPhone.

## On Linux

Aria puts the text on the clipboard and the selection, then presses
**Shift+Insert** to paste. The text stays on the clipboard. Aria can't tell
which app is in front, so per-app settings don't apply. Right Alt still works as
AltGr. Only a press on its own starts dictation.

Some desktops don't let Aria press keys, such as Wayland with no remote desktop
portal. Then the default `dictation.output_mode`, `insert-or-copy`, copies the
text for you to paste. With `insert`, the dictation fails. `insert-and-submit`
doesn't work on Linux. For more, see
[No text appears](./troubleshooting.md#no-inserted-text).

Next, [dictate in a terminal](./terminal-dictation.md).
