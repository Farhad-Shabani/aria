{{#title Search history, run commands, or start a chat - Aria User Guide}}

# Search bar

Available on Mac.

Search history, run a command, or start a chat. Aria sends your chat
questions to [your assistant](./chat.md#before-you-start). When you run
a [prompt](./privacy.md#prompts) on an entry, Aria sends the entry's text.

To open the search bar, hold the Aria key and tap **Command**. You can
[change this shortcut](./settings.md#change-a-shortcut).

## Search

Start typing to see matching commands and history entries. Press **Esc** to go
back a step or close the search bar.

With **All** selected, click the microphone in the empty search field and speak.
Pause or tap the Aria key to stop. Press **Esc** to cancel.
Aria searches without sending your words to your assistant.

To show one kind of history, click its button under the search field:

| Button | Shows |
|---|---|
| **All** | Everything |
| Microphone | Dictations |
| Waveform | Transcriptions |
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

To change a setting without opening a window:

1. Type `/settings` and press **⇥**.
2. Type part of the setting's name, such as “mute”.
3. Press **Return** to turn it on or off, or to see its choices.

<aria-window view="settings" label="Searching settings for mute finds Mute while recording, which is on. Return turns it off."></aria-window>

**All** shows every setting. Each button after it shows one page of settings, and
the last shows the [settings file](./settings.md#edit-the-file)'s own keys. Press
**⌃⇥** for the next button. Your search stays.

For a number or a file path, type the new value and press **Return**. Some
settings, such as shortcuts and your speech model, open in the **Settings**
window instead. To open the window at any setting it shows, press **⌘,**.

## Choose an assistant model

To change the model for new chats and prompts:

1. Type “model” or “/model” and press **Return**.
2. Find a model by name or by assistant.
3. Select a model and press **Return**.

<aria-window view="models" label="A checkmark shows the current model, Sonnet from Claude Code"></aria-window>

To let the assistant pick the model, choose **Assistant Default**. Existing
chats keep their assistant.

If you choose **Change Server**, the new server also handles
[text cleanup](./privacy.md#text-cleanup-with-a-local-model). It receives
earlier messages when you resume a [local chat](./privacy.md#chats).
**The server may send that text off your Mac.**

Next, find past work in [History](./history.md).
