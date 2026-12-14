{{#title Turn speech into finished text with prompts - Aria User Guide}}

# Prompts

A prompt turns what you say into finished text, typed where you were. Say “tell
Sam I'm running late”, and a Reply prompt types a friendly message.

Prompts use the assistant you set up for [Chat](./chat.md#before-you-start).
Prompt shortcuts need the Mac app open.

**What you say and the prompt's instructions go to your assistant. Claude Code
and Codex may send them to cloud services.** Only text goes, never your audio.
See [Privacy](./privacy.md#prompts).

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

A few plain lines are enough. For example, a Polish prompt set to **Rewrite
them**:

```markdown
Turn this into clean written text. Remove filler words and fix grammar.
Keep my meaning, names, and numbers.
```

Each prompt is a Markdown file in `~/.aria/prompts`, named after the prompt. To
use an existing file, click **Choose…** in that form, or **+** in **Settings →
Prompts**. You can have up to 16 prompts.

Prompts run without your assistant's tools, so they can't read files, search the
web, or run commands. For project help, use [Chat](./chat.md).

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

## Edit or remove

- **Edit it:** Select it in the search bar and press **⌘E**, or edit its file.
  Changes apply on the next run.
- **Turn it off:** Use the switch on its page in **Settings → Prompts**. Its
  shortcut stops, and the search bar hides it.
- **Remove it:** In **Settings → Prompts**, select the prompt and click **−**,
  or Control-click its row and choose **Remove Prompt**. Its file stays.

## Use a terminal

Prompts run from a terminal on a Mac or Linux, with Aria's background service
running:

```sh
aria prompt run Polish --text "so um I think we ship on friday"
```

The command prints the reply. Without `--text`, it reads text you pipe in.
**Esc** or **Ctrl-C** cancels.

| Add | To |
|---|---|
| `--entry ID` | Run it on a [history](./history.md) entry |
| `--mode insert-or-copy` | Type or copy the reply, as a dictation does |
| `--instructions TEXT` | Run your own instructions once, in place of a name |

With `--entry`, the reply also goes under that entry, while **Save history** is
on. Your own instructions run as **Write from them**.

To add a prompt:

```sh
aria prompt add \
  --name Polish \
  --instructions "Turn this into clean written text."
```

Add `--kind compose` for **Write from them**, or `--file FILE` to use a file.
Other commands take a prompt's ID or name:

| Command | Does |
|---|---|
| `aria prompt list` | Lists prompts and their IDs. Add `--json` |
| `aria prompt remove Polish` | Removes it. Its file stays |

To turn a prompt off, run `aria settings set prompts.ID.enabled off`. See the
[CLI reference](./cli.md#prompts) for all `aria prompt` subcommands.

## When it fails

If a prompt fails, the status pill shows an error and nothing types in. A
shortcut run keeps nothing in history, so say it again. Common causes:

- The prompt file moved. Its row in Settings shows **File not found**. Choose
  the file again.
- The prompt file is empty, larger than 16 KiB, or not text.
- Your assistant isn't installed or signed in. Check it in **Settings → General
  → Assistant** or with `aria assistant status`, and see
  [Sign in to your assistant](./chat.md#sign-in-to-your-assistant).

Next, let your assistant remember things across chats with
[Memory](./memory.md).
