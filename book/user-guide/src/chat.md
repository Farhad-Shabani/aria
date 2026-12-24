{{#title Chat by voice, in the search bar, or in a terminal - Aria User Guide}}

# Chat

On your Mac, ask by voice or type in the
[search bar](./search-bar.md#start-a-chat).
**Your assistant may send your question, project files, and skill instructions
to cloud services.** Aria sends your assistant text, never audio.

Your assistant may [save chats](./privacy.md#chats) even with **Save history**
off. To keep requests on your computer, [use a local model](#use-a-local-model).

On macOS and Linux, you can [ask in a terminal](#ask-in-a-terminal).

## Before you start

Install one assistant. Check that its command runs in your terminal.

| Assistant | Command | `assistant.id` |
|---|---|---|
| [Claude Code](https://code.claude.com/docs/en/setup) | `claude` | `claude-code` |
| [Codex CLI](https://learn.chatgpt.com/docs/codex/cli) | `codex` | `codex` |
| [Antigravity CLI](https://antigravity.google/download/#antigravity-cli) | `agy` | `antigravity` |

If Aria was open, [restart Aria](./settings.md#apply-changes).
[Choose your assistant](#choose-an-assistant), then
[sign in](#sign-in-to-your-assistant).

## Ask by voice

On your Mac, you can ask without a project.

1. Hold the Aria key and tap **Shift**, then let go.
2. Ask your question.
3. Tap the Aria key to send.

The reply appears in the search bar. To cancel while you wait, tap the Aria
key again.

<aria-pill-run script="ask"></aria-pill-run>

Claude Code, Codex, and Antigravity can use personal skills automatically.
If you have a drafting skill, try “Draft a reply to Sam.”
Skills don't give your assistant permission to edit files.

## Continue a chat

Ask again to continue. Close the search bar to start a new chat.
To reopen a saved chat on your Mac:

1. Select it under **Chats** in the search bar and press **⌘↩**.
2. Type your question or click the microphone to
   [dictate it](./search-bar.md#search).
3. Click the up arrow or press **Return** to send.

The same assistant answers in the same folder.

| Press | To |
|---|---|
| **↑** or **↓** | Select a question or reply |
| **⇧↑** or **⇧↓** | Select more |
| **⌘C** | Copy the selection |
| **Return**, with nothing typed | Type the selection in the previous app |
| **⌘.** | Stop a reply |
| **⌘E** | Rename the chat |

## Ask about an entry {#ask-about-an-entry-or-a-result}

Start a chat that quotes a dictation, transcript, or prompt result:

1. Select the entry in the search bar and press **⌘↩**.
2. Press **↑** or **↓** to choose the text to quote.
3. Type your question and press **Return**.

## Use a terminal {#ask-in-a-terminal}

On a Mac or Linux, open a terminal in a project you're comfortable sharing:

```sh
aria ask --project "$PWD" "What does this project do?"
```

The reply appears in your terminal. Antigravity doesn't load project
instructions automatically. Ask it to read the file by name.

Omit the question to speak instead. Silence ends the recording. Press **Esc**
or **Ctrl-C** to cancel.

Each folder and assistant has a chat separate from the search bar. Add `--new`
to start fresh. See [all `aria ask` options](./cli.md#ask-and-assistants).

## Choose an assistant

On your Mac, choose your assistant in **Settings → General → Assistant**.
Changes apply to the next chat or prompt. Claude Code is the default. If your
assistant is missing, click **Open Install Page**.

In a terminal, choose an assistant by ID. For example:

```sh
aria settings set assistant.id antigravity
```

## Sign in to your assistant

On your Mac, click **Sign In** in **Settings → General → Assistant**. Leave
Settings open while you sign in.

If Codex can't finish signing in, click **Cancel**, then **Use Device Code**
and **Open Device Page**. Your ChatGPT account or workspace must allow device
codes.

In a terminal, check whether you need to sign in:

```sh
aria assistant status
```

If you're signed out, run:

```sh
aria assistant sign-in
```

Finish signing in through your browser. For Codex over SSH, add `--device-code`.

After sign-in, choose a **Model** in Settings. In a terminal, run
`aria assistant models` to list model IDs. For Antigravity, set
`assistant.models.antigravity` to the ID you want.

## Use a local model

**Local Provider** can't read project files. It remembers chats only with
**Save history** on.

**Cloud models send your request off your computer.** Download a model that
runs locally. For example, with [Ollama](https://ollama.com):

```sh
ollama pull qwen2.5:3b
```

On a Mac:

1. Choose **Local Provider** in **Settings → General → Assistant**.
2. Choose your model under **Model**.

You should see your server's port under **Model Server**. To use another port,
enter it there and press **Return**.

On Linux, add these lines to your settings file:

```toml
[provider]
endpoint = "http://127.0.0.1:11434/v1/chat/completions"

[assistant.models]
local-model = "qwen2.5:3b"
```

Then run `aria settings set assistant.id local-model`.

If you can't start a chat, see
[Troubleshooting](./troubleshooting.md#chat-cant-start).
