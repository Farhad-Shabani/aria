{{#title Command-line reference for aria - Aria User Guide}}

# CLI reference

Run `aria` commands from a terminal on macOS and Linux (`aria transcribe` is Mac
only). Run `aria --help` or `aria COMMAND --help` for full options, or
`aria --version` for the installed version.

Most commands talk to Aria's background service. Start it with the Mac app or
`aria service start`.

## Setup and service

Install models, manage [settings](./settings.md), and check Aria's background
service.

| Command | Does |
|---|---|
| `aria setup` | Pick engines, download models, and register the service |
| `aria setup --yes` | Run setup using every default |
| `aria setup --skip-models` | Run setup without downloading speech models |
| `aria setup --stt MODEL` | Switch speech model and download its files |
| `aria setup --server` | Switch speech recognition to your paired server |
| `aria setup --local` | Switch speech recognition back to this computer |
| `aria doctor` | Check settings, models, and the background service |
| `aria service install` | Register and start the background service |
| `aria service uninstall` | Stop and unregister the background service |
| `aria service start` | Start the registered background service |
| `aria service stop` | Stop the service until next login |
| `aria service status` | Report registration and whether the service answers |
| `aria events` | Stream live dictation, chat, speech, and transcription events |

### Models

Manage downloaded [speech models](./speech-model.md).

| Command | Does |
|---|---|
| `aria models list` | Show each model, its size, and what uses it (`--json`) |
| `aria models download NAME` | Download a model without changing settings |
| `aria models remove NAME` | Delete an unused model (alias: `rm`) |

### Settings

Read, update, and validate `~/.aria/settings.toml`. See
[Settings](./settings.md).

| Command | Does |
|---|---|
| `aria settings show [KEY]` | Print all settings or one key (`--json`) |
| `aria settings set KEY VALUE` | Write one or more `KEY VALUE` pairs (`--json`) |
| `aria settings reset KEY` | Remove a key so its default applies (`--json`) |
| `aria settings create` | Create `settings.toml` if missing and print its path |
| `aria settings check` | Validate `settings.toml` offline (`--json`) |
| `aria settings path` | Print the resolved path to `settings.toml` |
| `aria settings schema` | Print a JSON Schema for `settings.toml` |

## Dictation and speech

Dictate from a [terminal](./terminal-dictation.md), read text
[aloud](./tts.md), [transcribe](./transcribe-system-audio.md) what your
Mac plays, or watch [wake-word](./wake-word.md) dictation.

| Command | Does |
|---|---|
| `aria dictate` | Record one dictation and deliver its text |
| `aria say [TEXT]` | Read `TEXT` or stdin aloud (`-v VOICE`, `-r RATE`) |
| `aria say --stop` | Stop speech currently playing |
| `aria transcribe start` | Transcribe what your Mac plays (`-o PATH`, `-f` to follow, `-i` for [both sides of a call](./transcribe-system-audio.md#use-a-terminal)) |
| `aria transcribe follow` | Print the running transcript as it grows |
| `aria transcribe stop` | Stop transcribing |
| `aria transcribe status` | Show the current transcript's path or which app is in a call |
| `aria transcribe toggle` | Start when idle, stop when running (`-o PATH`) |
| `aria wake run` | Run wake-word listening in the foreground |
| `aria wake status` | Report whether wake-word listening is active |
| `aria wake log` | Print recent background service log lines |

Options for `aria dictate`:

| Flag | Does |
|---|---|
| `--mode MODE` | `insert`, `insert-and-submit`, `insert-or-copy`, or `copy` |
| `--toggle` | Record until **Esc**, a second run, or auto-stop |
| `--stream` | Type finalized words while you speak |
| `--no-project` | Skip project vocabulary for this recording |
| `--history-only` | Save to history without typing or copying |

## Vocabulary and voices

Manage [project vocabulary](./project-spellings.md) and
[voice profiles](./speaker-verification.md).

| Command | Does |
|---|---|
| `aria vocabulary status [DIR]` | Check whether a folder's vocabulary is ready |
| `aria vocabulary refresh [DIR]` | Rescan a folder's project vocabulary |
| `aria vocabulary forget [DIR]` | Clear cached names without turning off project vocabulary |
| `aria vocabulary list` | List words in your personal dictionary |
| `aria vocabulary add WORD` | Add a word to your dictionary |
| `aria vocabulary remove WORD` | Remove a word from your dictionary |
| `aria speaker list` | List enrolled voice profiles |
| `aria speaker enroll NAME` | Record a voice (`--role`, `--samples`, `--replace`) |
| `aria speaker owner NAME` | Make one profile the owner |
| `aria speaker remove NAME` | Delete a voice profile |

Pass `--role` as `owner` or `guest`, and `--samples` from `2` to `10`.

## History

Browse, search, retry, and delete [history](./history.md). Pass `--section` as
`dictation`, `transcription`, or `chat`, and `--yes` to skip confirmation.

| Command | Does |
|---|---|
| `aria history list` | List entries (`--section`, `--query TEXT`, `--json`) |
| `aria history show ID` | Print an entry's text or reply (`--json`) |
| `aria history rename ID [TITLE]` | Name an entry, or omit `TITLE` to clear it |
| `aria history delete ID` | Delete one entry, its results, and audio (`--yes`) |
| `aria history clear` | Delete all entries or one `--section` (`--yes`) |
| `aria history results ID` | List prompt results saved under an entry (`--json`) |
| `aria history retry ID` | Transcribe saved audio again (`--engine`, `--language`) |
| `aria history chat show NAME` | Print a chat's turns (`--assistant`, `--json`) |
| `aria history chat rename NAME NEW` | Rename a chat (`--assistant`) |
| `aria history chat delete NAME` | Delete a chat and results (`--assistant`, `--yes`) |

## Stats

Resetting your [usage stats](./privacy.md#usage-stats) doesn't delete history.

| Command | Does |
|---|---|
| `aria stats` | Show your totals (`--json`) |
| `aria stats reset` | Delete all stats (`--yes` to skip confirmation) |

## Assistants, prompts, and memory

Ask an assistant in [Chat](./chat.md), manage [Prompts](./prompts.md), and
inspect [Memory](./memory.md). Pass `--assistant` as `claude-code`, `codex`,
`antigravity`, or `local-model`.

### Ask and assistants

| Command | Does |
|---|---|
| `aria ask [TEXT]` | Ask by `TEXT`, stdin, or voice and print the reply |
| `aria ask --cancel TICKET` | Cancel a pending detached ask |
| `aria assistant models` | List models an assistant offers (`--assistant`, `--json`) |
| `aria assistant status` | Check whether an assistant is ready, exiting 1 if not (`--assistant`, `--json`) |
| `aria assistant sign-in` | Sign in (`--assistant`, Codex: `--device-code`) |

Options for `aria ask`:

| Flag | Does |
|---|---|
| `--project DIR` | Run the assistant and vocabulary in `DIR` |
| `--assistant ASSISTANT` | Override the assistant for this ask |
| `--model MODEL_ID` | Override the model for this ask |
| `--chat NAME` | Continue or start a named chat |
| `--new` | Start a fresh assistant session in the chat |
| `--detach` | Print a ticket and return (watch via `aria events`) |
| `--mode MODE` | Deliver the reply like `aria dictate` |
| `--toggle` | Record until **Esc**, a second run, or auto-stop |

### Prompts

| Command | Does |
|---|---|
| `aria prompt list` | List saved prompts (`--json`) |
| `aria prompt show PROMPT` | Print a prompt's instructions |
| `aria prompt add` | Save a new prompt (`--name`, `--file`, `--instructions`) |
| `aria prompt edit PROMPT` | Update a prompt's name, kind, file, or instructions |
| `aria prompt remove PROMPT` | Remove a prompt and keep its file |
| `aria prompt run [PROMPT]` | Run on `--text`, `--entry ID`, or stdin (`--mode`) |

Pass `--kind` as `rewrite` (default) or `compose` to `add` or `edit`. For
one-off runs, pass `--instructions TEXT` to `aria prompt run` instead of a saved
prompt.

### Memory

| Command | Does |
|---|---|
| `aria memory list` | List active facts (add `--pending` for review queue) |
| `aria memory why ID` | Show the quote and session behind a fact |
| `aria memory forget ID` | Delete one fact |
| `aria memory review` | Approve or reject pending facts interactively |
| `aria memory consolidate` | Extract facts from recent chats now |
| `aria memory lexicon` | Show learned words (`--forget-pair ID`, `--json`) |
| `aria memory clear` | Delete all facts, learned words, and remembered chats |

## Speech server

Host or pair with your own [speech server](./server.md).

| Command | Does |
|---|---|
| `aria serve --bind ADDRESS` | Host speech recognition on `ADDRESS` |
| `aria remote invite --endpoint URL` | Print a pairing invitation |
| `aria remote pair` | Pair using an invitation from stdin (`--json`) |
| `aria remote revoke FINGERPRINT` | Revoke a paired client and cancel its job |
| `aria remote forget` | Forget the paired server and this computer's key |
