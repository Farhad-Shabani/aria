{{#title Chat with Claude Code, Codex, or a local model by voice - Aria User Guide}}

# Chat

Ask Claude Code, Codex, or a local model a question by voice. Your assistant can
work in your project folder, so you can ask about your code.

**Your request, and project files your assistant reads, may go to cloud
services.** Only text goes, never audio. Your assistant keeps its own records of
each chat. See [Privacy](./privacy.md#chats). To keep requests on your computer,
[use a local model](#use-a-local-model).

## Before you start

1. Install [Claude Code](https://code.claude.com/docs/en/setup) or the
   [Codex CLI](https://learn.chatgpt.com/docs/codex/cli).
2. Check that `claude` or `codex` runs in your terminal.
3. [Choose it](#choose-an-assistant) in **Settings → General → Assistant** (or
   via CLI on Linux).
4. [Sign in to your assistant](#sign-in-to-your-assistant).

If you installed it after Aria started,
[restart Aria](./settings.md#apply-changes) so it can find the assistant.

## Ask by voice

On a Mac, you can ask without a project. Aria uses a separate folder for
general questions unless you set `assistant.workdir` or Aria remembers a
project. If you named a project in a question with `aria ask` in Terminal,
Aria uses that project first, as long as it can still find it.

1. Hold the Aria key and tap **Shift**, then let go.
2. Ask your question.
3. Tap the Aria key to send.

You should see the chat open in the search bar, with the reply arriving under
your question. To cancel while your assistant thinks, tap the Aria key once
more.

<aria-pill-run script="ask"></aria-pill-run>

Once the reply arrives, your next ask continues the same chat. This works while
the search bar shows the chat. Close the search bar, and the next ask starts a
new chat.

## Continue a chat

On a Mac:

1. Open the search bar, select a chat under **Chat History**, and press **⌘↩**.
2. After the reply arrives, type in the field at the bottom or dictate with the Aria key.
3. Press **Return** to send your follow-up.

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

`aria ask` works on a Mac and on Linux. Open a terminal in a project you're
comfortable sharing, then run:

```sh
aria ask --project "$PWD" "What does this project do?"
```

You should see the reply in your terminal. `--project` gives your assistant a
folder to work in. Your assistant runs with read-only settings to limit file
changes. It can still read files and send their content to its service.

Leave out the question to speak it instead. Silence ends the recording. Press
**Esc** or **Ctrl-C** to cancel.

Each request continues the chat for that folder and assistant. This chat is
separate from your chats in the search bar. To start fresh, add `--new`. To keep
separate chats in one folder, add `--chat NAME`. See the
[CLI reference](./cli.md#ask-and-assistants) for all `aria ask` options.

## Choose an assistant

On a Mac, open **Settings → General → Assistant** to choose an **Assistant** and
a **Model**. Claude Code is the default. A change applies to the next chat or
prompt. If yours isn't installed, click **Open Install Page**, or switch to an
installed one offered below it.

**Default** lets the assistant choose a model, and **Other…** takes a model ID.
[Local Provider](#use-a-local-model) has no default, so it needs a model.

To choose them in a terminal:

```sh
aria settings set assistant.id codex
aria assistant models
aria settings set assistant.models.codex "MODEL_ID"
```

`assistant.id` takes `claude-code`, `codex`, or `local-model`. `aria assistant
models` lists the model IDs your assistant offers. For one request only, add
`--assistant codex` or `--model "MODEL_ID"`.

## Sign in to your assistant

Your assistant's command-line app signs in with its provider and keeps its own
credentials. Aria never asks for your password or API key.

On a Mac:

1. Open **Settings → General → Assistant**.
2. If your assistant isn't signed in, click **Sign In**.
3. Finish signing in with your browser.

Once signed in, your assistant's models appear under **Model**.

If Codex can't finish in your browser, click **Cancel**, then **Use Device
Code** and **Open Device Page**. Your ChatGPT account or workspace must allow
device code sign-in.

To sign in from a terminal, such as on Linux:

```sh
aria assistant status
aria assistant sign-in
```

For Claude Code, `claude` opens your browser. For Codex, Aria prints the sign-in
page and opens it on your Mac. Over SSH, add `--device-code` for Codex. You
should see that your assistant is signed in.

**`codex login` signs out the Codex account you use now before it signs in.**
If Aria can't sign your assistant in, run `claude auth login` or `codex login`.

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
