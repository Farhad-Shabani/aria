{{#title Clean up and format dictated text - Aria User Guide}}

# Text cleanup

Choose **English** in **Settings → Recognition → Language** to format spoken
numbers, dates, and symbols. Aria's built-in rules don't send your text to a
server.

With **Automatic** or another language, Aria skips the English rules even
when you speak English. It still uses your
[project vocabulary](./project-spellings.md) and joins spelled letters.
If the transcript says `P 0`, Aria types `P0`. It leaves `P zero` alone.

## Spoken formatting

These examples work in **English** even when **Clean up text** is off:

| Say | Typed |
|---|---|
| “two point five” | `2.5` |
| “twenty fifteen” | `2015` |
| “nine fifty five pm” | `9:55 PM` |
| “March fifth” | `March 5` |
| “V two point four” | `v2.4` |
| “P zero” | `P0` |
| “four K” | `4K` |
| “user underscore id” | `user_id` |
| “press dot rs” | `press.rs` |
| “git commit hyphen hyphen amend” | `git commit --amend` |

“Dot” joins two numbers, or a name and its file suffix. After a word like “the”,
it stays a word: “the dot com bubble”. For `/`, say “forward slash”. A bare
“slash” stays a word. In apps you write prose in, such as Messages, Notes, and
Safari, the slash joins the words around it. “and forward slash or” types
`and/or`. In other apps, such as a terminal, it keeps the space before it. “run
forward slash review” types `run /review`.

## Clean up text

Aria drops “um”, “uh”, and accidental repeats in English. To keep them, turn off
**Settings → Dictation → Clean up text**, or run:

```sh
aria settings set dictation.cleanup.enabled off
```

When Aria doesn't type text while you speak, **Clean up text** also applies
spoken corrections in English. “Send it to Ali, scratch that, to Sara” becomes
“Send it to Sara”. The cue must be “actually”, “scratch that”, “I mean”, or “no
wait”. The correction must end the sentence. It can change one number, or one
name after a repeated word such as “to”.

The setting turns fillers and corrections on or off together. To keep only one,
set the other off in your settings file:

```toml
[dictation.cleanup]
enabled = true
fillers = true      # drops "um", "uh", and accidental repeats
backtrack = false   # keeps spoken corrections as you said them
```

## Use a local model

A local model can fix punctuation and capitalization even with **Automatic**
selected. Aria sends your text to the model server on your Mac.

**A cloud model sends your text off your Mac.** With
[Ollama](https://ollama.com) installed, download a model that runs on your Mac,
such as `qwen2.5:3b`:

```sh
ollama pull qwen2.5:3b
```

Cleanup uses the same [model server](./chat.md#use-a-local-model) as Chat. Once
it's set up, run:

```sh
aria settings set dictation.cleanup.llm.model qwen2.5:3b
```

The model runs only while **Clean up text** is on, and never on text typed while
you speak. It skips dictations under 4 words. If it's slow, or adds words you
didn't say, you get the text without it. To check the setup, run `aria doctor`
and look for the `cleanup model` line. To turn the model off and keep your
choice, run `aria settings set dictation.cleanup.llm.enabled off`.

Next, [start dictation with your voice](./wake-word.md).
