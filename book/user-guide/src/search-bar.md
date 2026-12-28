{{#title Search history, run commands, or start a chat - Aria User Guide}}

# Search bar

Available on Mac.

Search history, run a command, or start a chat. Aria sends your chat
questions to [your assistant](./chat.md#before-you-start). When you run
a [prompt](./privacy.md#prompts) on an entry, Aria sends the entry's text.

To open the search bar, hold the Aria key and tap **Command**. You can
[change this shortcut](./settings.md#change-a-shortcut).

## Search

Start typing to see matching commands and history entries.

Press **Esc** to clear your search or go back one step. If you expanded
prompt results, **Esc** hides them first.

Press **⌘Esc** to start a fresh search. From there, **Esc** closes the search
bar.

With **All** selected, click the microphone in the empty search field and speak.
Pause or tap the Aria key to stop. Press **Esc** to cancel.
Aria searches without sending your words to your assistant.

To show one kind of history, click its button under the search field:

| Button | Shows |
|---|---|
| **All** | Everything |
| Microphone | Dictations |
| Waveform | [Call](./transcribe-calls.md) and [video](./transcribe-system-audio.md) transcripts |
| Speech bubble | Chats |

Press **⌃⇥** for the next button, or **⌃⇧⇥** for the one before.

Press **↓** and **↑**, or **⌃N** and **⌃P**, to move. Press **Return** to type
the selected entry into the app you were in. Press **⌘↩** to open it in the
search bar instead.

<aria-pill-run script="search"></aria-pill-run>

## Start a chat

**Your assistant may send your question and project files to cloud services.**
To keep questions on your computer,
[use a local model](./chat.md#use-a-local-model).

1. With **All** selected, type or dictate your question.
2. Click the up arrow in the search field to send it.

To send with the keyboard, select **Start New Chat** and press **Return**.

To use a saved prompt or personal skill:

1. Type `/` and part of its name.
2. Select it and press **⇥**.
3. Type or dictate your message, then press **Return**.

Unlike a [prompt shortcut](./prompts.md#use-a-prompt), a prompt in chat
doesn't limit [access to project files](./privacy.md#chats).

<aria-window view="home" query="/draft"
  label="Typing /draft selects the draft skill. Tab or Return uses it."></aria-window>

## Act on an entry

| Press | To |
|---|---|
| **⇥** | Run a [prompt](./prompts.md) on it |
| **⌘1**–**⌘9** | Run that numbered prompt on it at once |
| **⌘C** | Copy it |
| **⌘E** | Rename it |
| **⌘R** | Transcribe it again, when it's open and Aria kept its audio |
| **⌘⌫** | Delete it, after you confirm |
| **⌘K** | See every action |

To run your own instructions once, press **⇥**, type them, and choose **Run
“…”**. Press **Return** on the result to type it, or **⌘S** to keep the
instructions as a prompt.

## Run a command

Type a command's name and press **Return**. Start with `/` to skip history.
For example, `/mic` finds **Choose Microphone…**.

<aria-window view="commands" label="Commands and prompts without history entries"></aria-window>

## Change a setting

1. Type `/settings`.
2. Press **⇥** to list settings. **Return** opens the **Settings** window.
3. Type “mute” to find **Mute while recording**.
4. Press **Return** to turn it on or off.

<aria-window view="settings"
  label="Mute while recording is on. Return turns it off."></aria-window>

For other settings, **Return** shows choices, lets you type a value, or opens
the **Settings** window. Click the file icon to see settings the window doesn't
show.

## Check your word count

Type `/stats` and press **Return**. If stats are off, press **⌘↩** to turn
them on.

Point at a day to see how many words you dictated that day. Press **⌘,** to
see all your [usage stats](./privacy.md#usage-stats) in **Settings**.

## Choose an assistant model

To change the model for new chats and prompts:

1. Type `/model` and press **Return**.
2. Search by name or click an assistant's icon to see only its models.
3. Select a model and press **Return**.

<aria-window view="models"
  label="A checkmark shows the current model, Sonnet."></aria-window>

To let the assistant pick the model, choose **Assistant Default**. Existing
chats keep their assistant.

If you choose **Change Server**, the new server also handles
[text cleanup](./privacy.md#text-cleanup-with-a-local-model). It receives
earlier messages when you resume a [local chat](./privacy.md#chats).
**The server may send that text off your Mac.**

Next, find past work in [History](./history.md).
