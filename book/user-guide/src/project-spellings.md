{{#title Correct dictation with project vocabulary - Aria User Guide}}

# Project vocabulary

Dictation spells names the way your project writes them. Say “aria dash stt” in
a project that has an `aria-stt` folder, and you get `aria-stt`.

Aria reads file, folder, and branch names, never file contents, and keeps them
in memory only. Project vocabulary is on by default for dictation, not Mac
Audio. For words of your own, add them to
[your dictionary](#add-your-own-words).

## Project folder

On a Mac, the app in front gives the folder. In a terminal, it's the folder of
the shell or tmux pane in the tab. In another app, it's the folder of the front
window's document. `aria dictate` uses the folder you run it from.

The project is the nearest git repository at or above that folder, or the folder
itself. It's never your home folder, a disk's top folder, a network volume, or
another account's folder.

On a Mac, a thin blue line along the lower edge of the
[status pill](./status-pill.md) shows that a dictation uses project names. It
brightens once the names are ready.

## Choose a folder

When the app in front gives no folder, dictation uses the one you choose. On
Linux, that's every dictation except `aria dictate`. On a Mac, click **Choose…**
beside **Folder** in **Settings → Recognition**. Or, from a terminal in that
folder, run:

```sh
aria settings set dictation.vocabulary.dir "$PWD"
aria vocabulary status
```

You should see a line that starts with `Ready`, such as `Ready: 784 of 784
names`. Then say a name from the folder. For example, “cargo dot toml” types
`Cargo.toml`.

## Which names

A name counts only when it contains `.`, `-`, or `_` and is short to say.
`Cargo.toml` and `vex16.rs` count, while `README` and `icon-1024-dark.png`
don't. Hidden files and folders, and anything a `.gitignore` excludes, are
skipped. Branch names count too, so “origin forward slash main” types
`origin/main`.

If two names sound the same, such as `aria-stt` and `aria_stt`, neither is
corrected.

Names refresh when you dictate, at most every 30 seconds. To refresh them now,
such as after you rename files:

```sh
aria vocabulary refresh "$PWD"
```

The refresh runs in the background. Run `aria vocabulary status "$PWD"` to see
when it's done.

## Add your own words

Your dictionary holds words to always spell your way, such as names of people or
products. In a project, the project's names apply too.

On a Mac, type a word in [the search bar](./search-bar.md) and press **⌘D** to
add it. Choose **Dictionary…** to see your words, and press **⌘⌫** to remove
one.

To add a word in a terminal:

```sh
aria vocabulary add Adzviser
```

`aria vocabulary list` lists your dictionary, and `aria vocabulary remove`
removes a word. Words live in `~/.aria/vocabulary/dictionary.txt`, one per line
(`#` starts a comment), so you can edit the file directly. Aria ignores the
whole file while any line is invalid. [Memory](./memory.md) can learn how your
words get misheard.

## Read the status

`aria vocabulary status "$PWD"` prints the folder's project and how many names
are in use. Without a folder, it checks your chosen folder.

| Status | Means | Do |
|---|---|---|
| `Ready` | Names are in use | Nothing |
| `Refreshing` | Folder is being read | Check again |
| `Stale` | Previous names stay in use | Dictate there, or refresh |
| `partial`, `TooLarge` | Too many names or unreadable | Pick a smaller folder |
| `Unavailable` | No names yet, or evicted | Dictate there, or refresh |
| `Disabled` | Off, or no folder chosen | Pass a folder, or turn on |

## Turn it off

On a Mac, turn off **Use project vocabulary** in **Settings → Recognition**. In
a terminal, run:

```sh
aria settings set dictation.vocabulary.enabled off
```

Your dictionary words still apply. To skip project names for one dictation, run
`aria dictate --no-project`. To drop cached names for a project, run
`aria vocabulary forget "$PWD"`. The next dictation there reads them again. See
the [CLI reference](./cli.md#vocabulary-and-voices) for all `aria vocabulary`
commands.

Next, set up [voice profiles](./speaker-verification.md), so dictation types
only your voice.
