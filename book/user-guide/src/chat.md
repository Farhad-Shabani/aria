{{#title Chat with Claude Code, Codex, Antigravity, or a local model by voice - Aria User Guide}}

# Chat

Ask a question by voice, even about your code. **Your assistant may send your
request and project files to cloud services.** Aria sends text, never audio.
Assistants can [keep their own records](./privacy.md#chats) even with **Save
history** off. To keep requests on your computer,
[use a local model](#use-a-local-model).

## Before you start

Install one command-line app and check that its command runs in your terminal:

| Install | Command | `assistant.id` |
|---|---|---|
| [Claude Code](https://code.claude.com/docs/en/setup) | `claude` | `claude-code` |
| [Codex CLI](https://learn.chatgpt.com/docs/codex/cli) | `codex` | `codex` |
| [Antigravity CLI](https://antigravity.google/download/#antigravity-cli) | `agy` | `antigravity` |

If Aria was open, [restart Aria](./settings.md#apply-changes).
Then [choose your assistant](#choose-an-assistant) and
[sign in](#sign-in-to-your-assistant).

## Ask by voice

On a Mac, you can ask without a project.

1. Hold the Aria key and tap **Shift**, then let go.
2. Ask your question.
3. Tap the Aria key to send.

You should see the reply in the search bar. To cancel while you wait, tap the
Aria key again.

<aria-pill-run script="ask"></aria-pill-run>

After the reply, ask again to continue. Close the search bar to start a new
chat next time.

## Continue a chat

On a Mac:

1. Open the search bar, select a chat under **Chat History**, and press **⌘↩**.
2. After the reply arrives, type your follow-up or dictate it with the Aria key.
3. Press **Return** to send it.

The follow-up goes to the same assistant, in the same folder. In the chat:

| Press | To |
|---|---|
| **↑** or **↓** | Select a question or reply |
| **⇧↑** or **⇧↓** | Select more |
| **⌘C** | Copy the selection |
| **Return**, with nothing typed | Type the selection into the app you came from |
| **⌘.** | Stop a reply |
| **⌘E** | Rename the chat |

## Ask about an entry {#ask-about-an-entry-or-a-result}

You can ask about a dictation, a transcript, or a prompt result. This starts a
new chat that quotes it.

1. In the search bar, select an entry and press **⌘↩**.
2. Press **↑** or **↓** to choose its text or one of its prompt results.
3. Type a question in the field at the bottom, then press **Return**.

## Use a terminal {#ask-in-a-terminal}

On a Mac or Linux, open a terminal in a project you're comfortable sharing:

```sh
aria ask --project "$PWD" "What does this project do?"
```

You should see the reply in your terminal. `--project` names your project
folder. Aria asks command-line assistants to use read-only tools. Antigravity
doesn't load project instructions automatically. Ask it to read the file by
name.

Leave out the question to speak it instead. Silence ends the recording. Press
**Esc** or **Ctrl-C** to cancel.

Each folder and assistant has a chat separate from the search bar. Add `--new`
to start fresh or `--chat NAME` to keep separate chats in one folder.
See [all `aria ask` options](./cli.md#ask-and-assistants).

## Choose an assistant

On a Mac, choose an **Assistant** and **Model** in **Settings → General →
Assistant**. Aria uses Claude Code by default. Changes apply to the next chat
or prompt. If your assistant is missing, click **Open Install Page**.

**Default** lets the assistant choose a model, and **Other…** takes a model ID.
[Local Provider](#use-a-local-model) has no default, so it needs a model.

In a terminal, set `assistant.id`. For example, to choose Antigravity:

```sh
aria settings set assistant.id antigravity
```

After sign-in, `aria assistant models` lists model IDs. To choose one, set
`assistant.models.antigravity` to its ID. For one question, add
`--assistant antigravity` or `--model MODEL_ID` to `aria ask`.

## Sign in to your assistant

On a Mac:

1. Open **Settings → General → Assistant**.
2. If your assistant isn't signed in, click **Sign In**.
3. Leave Settings open while you sign in with your browser.

You should see your assistant's models under **Model**.

If Codex can't finish in your browser, click **Cancel**, then **Use Device
Code** and **Open Device Page**. Your ChatGPT account or workspace must allow
device code sign-in.

In a terminal, check your assistant:

```sh
aria assistant status
```

If you're signed out, run:

```sh
aria assistant sign-in
```

Claude Code and Antigravity open your browser. For Codex, Aria prints the
sign-in link and opens it on your Mac. Over SSH, add `--device-code` for
Codex only. You should see that your assistant is signed in.

## Use a local model

The **Local Provider** assistant sends your request to a model server on your
computer, such as [Ollama](https://ollama.com). It can't read your project, and
it remembers a chat only while **Save history** is on.

**A cloud model sends your request off your computer.** Choose a model that runs
on your computer.

Download a model:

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

If a chat can't start its assistant, see
[Troubleshooting](./troubleshooting.md#chat-cant-start). Next, turn what you say
into finished text with a [prompt](./prompts.md).
