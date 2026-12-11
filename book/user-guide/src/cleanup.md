{{#title Clean up and format dictated text - Aria User Guide}}

# Text cleanup

Aria writes numbers, dates, and symbols the way you'd type them. Turn on **Clean
up text** to also drop “um” and apply corrections you say aloud.

## Spoken formatting

Spoken formatting is always on:

| Say | Typed |
|---|---|
| “two point five” | `2.5` |
| “twenty fifteen” | `2015` |
| “nine fifty five pm” | `9:55 PM` |
| “March fifth” | `March 5` |
| “V two point four” | `v2.4` |
| “P zero” | `P0` |
| “four K” | `4K` |
| “T L D R” | `TLDR` |
| “user underscore id” | `user_id` |
| “press dot rs” | `press.rs` |
| “git commit hyphen hyphen amend” | `git commit --amend` |

“Dot” joins two numbers, or a name and its file suffix. After a word like “the”,
it stays a word: “the dot com bubble”. For `/`, say “forward slash”. A bare
“slash” stays a word. In apps you write prose in, such as Messages, Notes, and
Safari, the slash joins the words around it. “and forward slash or” types
`and/or`. In other apps, such as a terminal, it keeps the space before it. “run
forward slash review” types `run /review`.

For your own names and terms, see [Project vocabulary](./project-spellings.md).

## Clean up text

To drop “um”, “uh”, and repeated words, turn on **Settings → Dictation → Clean
up text**, or run:

```sh
aria settings set dictation.cleanup.enabled on
```

With **Deliver** set to **After recording stops**, **Clean up text** also
applies spoken corrections in English. “Send it to Ali, scratch that, to Sara”
becomes “Send it to Sara”. The cue must be “actually”, “scratch that”, “I mean”,
or “no wait”. The correction must end the sentence. It can change one number, or
one name after a repeated word such as “to”.

The setting turns fillers and corrections on or off together. To keep only one,
set the other off in your settings file:

```toml
[dictation.cleanup]
enabled = true
fillers = true      # drops "um", "uh", and repeated words
backtrack = false   # keeps spoken corrections as you said them
```

## Use a local model

A language model can also fix punctuation, capitals, and harder corrections. It
runs in a server on your Mac, and your text goes only to that server.

**A cloud model sends your text off your Mac.** With
[Ollama](https://ollama.com) installed, download a model that runs on your Mac,
such as `qwen2.5:3b`:

```sh
ollama pull qwen2.5:3b
```

Add these lines to your settings file, then restart Aria:

```toml
[provider]
endpoint = "http://127.0.0.1:11434/v1/chat/completions"

[dictation.cleanup.llm]
model = "qwen2.5:3b"
```

The model runs only while **Clean up text** is on and **Deliver** is **After
recording stops**. It skips dictations under 4 words. If it's slow, or adds
words you didn't say, you get the text without it. To check the setup, run `aria
doctor` and look for the `cleanup model` line. To turn the model off and keep
these lines, add `enabled = false` under `[dictation.cleanup.llm]`.

Next, [start dictation with your voice](./wake-word.md).
