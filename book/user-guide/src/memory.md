{{#title Let your assistant remember facts about you - Aria User Guide}}

# Memory

Available on Mac.

Memory lets your assistant remember what you tell it, such as your role or the
tools you use, and bring it into later chats. It also learns words Aria
mishears.

**Memory sends your spoken requests to Claude, even from Local Provider chats.**
It's off by default. See [Privacy](./privacy.md#memory) for what Aria keeps and
for how long.

## Turn on memory

1. Install and sign in to [Claude Code](./chat.md#before-you-start). Memory uses
   it to find facts, whichever assistant you chat with.
2. Add a [voice profile](./speaker-verification.md) and turn on **Only type my
   voice**. Memory saves only requests in your voice.
3. Turn on **Memory** in **Settings → Privacy**, then click **Turn On** to
   confirm.

After a chat, your spoken requests go to Claude, which picks out facts about
you. Facts it's sure of join your memory. Others wait for your review. Your
assistant then sees your facts in each chat.

## See your facts

To list your facts:

```sh
aria memory list
```

Each fact has an ID. `aria memory why ID` shows the request it came from.

To approve or reject the facts waiting for review:

```sh
aria memory review
```

Aria checks new chats for facts on its own. To check now, run `aria memory
consolidate`.

## Fix misheard words

Memory also learns which [dictionary](./project-spellings.md#add-your-own-words)
words Aria mishears, and fixes them in later dictations. To list these pairs:

```sh
aria memory lexicon
```

To delete one, run `aria memory lexicon --forget-pair ID`.

## Forget facts

To delete one fact for good, run `aria memory forget ID`. To delete every fact,
learned pair, and remembered chat:

```sh
aria memory clear
```

Clearing keeps your dictionary and your assistant's own records. Turning
**Memory** off stops saving requests and adding facts to chats. Learned pairs
still correct your dictations, and everything stays until you clear it. Deletion
isn't secure erasure and can't remove backups.

Next, [transcribe what your Mac plays](./transcribe-system-audio.md).
