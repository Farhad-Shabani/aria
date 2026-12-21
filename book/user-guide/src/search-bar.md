{{#title Search history, run commands, or start a chat - Aria User Guide}}

# Search bar

Available on Mac.

Use the search bar to find past dictations, transcripts, and chats. When you
run a prompt on an entry, Aria sends its text to
[your assistant](./privacy.md#prompts).

To open the search bar, hold the Aria key and tap **Command**. You can
[change this shortcut](./settings.md#change-a-shortcut).

## Search

Start typing to see matching commands and history entries. Press **Esc** to go
back a step or close the search bar.

To show one kind of history, click its button under the search field:

| Button | Shows |
|---|---|
| **All** | Everything |
| Microphone | Dictation History |
| Waveform | Transcription History |
| Speech bubble | Chat History |

Press **⌃⇥** for the next button, or **⌃⇧⇥** for the one before.

Press **↓** and **↑**, or **⌃N** and **⌃P**, to move. Press **Return** to type
the selected entry into the app you were in. Press **⌘↩** to open it in the
search bar instead.

<aria-pill-run script="search"></aria-pill-run>

## Start a chat

Type a question and select **Start New Chat** below the matches.
If nothing matches, Aria selects it for you. Press **Return** to send
your question to [your assistant](./chat.md#before-you-start).

Type `/` to choose a saved prompt or personal skill. Unlike a
[prompt shortcut](./prompts.md#use-a-prompt), a chat lets your assistant
keep its [usual access](./privacy.md#chats).

If you know the name, type `/` followed by the name and your message.
Press **Return** to send.

<aria-window view="home" query="/draft Thank Sam for the update" label="Return starts a chat with Claude Code using the draft skill."></aria-window>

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
