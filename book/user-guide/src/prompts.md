{{#title Turn speech into finished text with prompts - Aria User Guide}}

# Prompts

Turn what you say into finished text where you're typing. Aria sends your
words and instructions to your [Chat assistant](./chat.md#before-you-start)
as text, never audio.

**Your assistant may send that text to cloud services.** See
[Privacy](./privacy.md#prompts).

Prompt shortcuts need the Mac app open.

<aria-pill-run script="prompt"></aria-pill-run>

## Write a prompt

On a Mac:

1. Open [the search bar](./search-bar.md), type “new prompt”, and choose **New
   Prompt…**.
2. Enter a **Name**, and choose what to do with **Your words**:
   - **Rewrite them** keeps your meaning and changes the wording or style.
   - **Write from them** writes something new, such as a reply or a summary.
3. Type the instructions under **Instructions**.
4. Press **⌘↩** to save.

For example, to clean up a dictation, choose **Rewrite them** and enter:

```markdown
Turn this into clean written text. Remove filler words and fix grammar.
Keep my meaning, names, and numbers.
```

Each prompt is a Markdown file in `~/.aria/prompts`, named after the prompt. To
use an existing file, click **Choose…** in that form, or **+** in **Settings →
Prompts**. You can have up to 16 prompts.

For help with project files, use [Chat](./chat.md).

## Add a shortcut

In **Settings → Prompts**, open the prompt, click **Record**, and press a
shortcut such as **⌃⌥P**. Include **Control**, **Option**, or **Shift**
(**Command** alone belongs to the app in front). To clear a shortcut, click
**ⓧ** or press **Delete** while recording.

## Use a prompt

**In a terminal, line breaks may run each line as a command.** On a Mac, Aria
pastes results with line breaks in common terminals, leaving them on the
clipboard outside [Ghostty and tmux](./terminal-dictation.md#ghostty-and-tmux).
Other terminals and shells without bracketed paste, such as the `bash` built
into macOS, run each line.

1. Click into the app where you want the text.
2. Press the prompt's shortcut and speak.
3. Tap the Aria key to stop.

You should see the prompt's name in the [status pill](./status-pill.md), then
the result types in. To cancel while it works, tap the Aria key once more, or
press **Esc**. Once typing starts, you can't cancel.

The result types only into the app you started in. Switch apps before you stop,
and nothing goes to your assistant. Switch while it works, and you lose the
result. If the app doesn't take typed text, the result goes to the clipboard,
and the status pill says **copied**.

## Use the search bar

A prompt without a shortcut runs from the search bar:

1. Hold the Aria key and tap **Command**.
2. With nothing typed, press a prompt's number and speak, or type its name and
   press **Return**.
3. Tap the Aria key to stop.

The first nine prompts that are on get a number.

To [start a chat with a prompt](./search-bar.md#start-a-chat) instead,
type `/` before its name.

## Edit or remove

- **Edit it:** Select it in the search bar and press **⌘E**, or edit its file.
  Changes apply on the next run.
- **Turn it off:** Use the switch on its page in **Settings → Prompts**. Its
  shortcut stops, and the search bar hides it.
- **Remove it:** In **Settings → Prompts**, select the prompt and click **−**,
  or Control-click its row and choose **Remove Prompt**. Its file stays.

## Use a terminal

On a Mac or Linux, keep Aria's background service running. To add a prompt:

```sh
aria prompt add --name Polish --instructions "Turn this into clean text."
```

To try it:

```sh
aria prompt run Polish --text "so um I think we ship on friday"
```

You should see the reply in your terminal. Without `--text`, Aria reads text
you pipe in. See [all prompt commands](./cli.md#prompts).

## When it fails

If a shortcut fails, Aria keeps nothing in history. Before you try again:

- If **Settings → Prompts** shows **File not found**, choose the file again.
- Check that the file contains text and is no larger than 16 KiB.
- Check that you've [signed in](./chat.md#sign-in-to-your-assistant).
