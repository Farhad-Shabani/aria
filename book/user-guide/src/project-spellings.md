{{#title Correct dictation with project vocabulary - Aria User Guide}}

# Project vocabulary

Dictation spells names the way your project writes them. Aria reads file,
folder, and branch names along with text files in your project. Say
“aria dash stt” in a project with an `aria-stt` folder, and you get `aria-stt`.

Project vocabulary is on by default for dictation, not Mac Audio. The index
stays in memory. Names you dictate can appear in saved history. See
[Privacy](./privacy.md) for what Aria reads and skips. Add your own words to
[your dictionary](#add-your-own-words).

## Project folder

On a Mac, the app in front gives the folder: a terminal's shell or tmux pane, or
another app's front document. `aria dictate` uses the folder you run it from.
The project is the nearest git repository at or above that folder, or the folder
itself — never your home folder, a disk's top folder, a network volume, or
another account's folder.

On a Mac, a blue line on the [status pill](./status-pill.md) brightens once
project names are ready.

## Choose a folder

When the app in front gives no folder (always on Linux except `aria dictate`),
Aria uses your chosen folder. On a Mac, click **Choose…** beside **Folder** in
**Settings → Recognition**, or run:

```sh
aria settings set dictation.vocabulary.dir "$PWD"
aria vocabulary status
```

You should see `Ready`, such as `Ready: 784 of 784 names`. Say
“cargo dot toml” to type `Cargo.toml`.

## Which names

File and folder names count when they contain `.`, `-`, or `_` and stay short to
say (such as `Cargo.toml` and `vex16.rs`, not `README` or `icon-1024-dark.png`).
Aria looks inside `.github`, `.cargo`, `.gitlab`, `.circleci`, `.vscode`, and
`.devcontainer` at the project root. It skips other hidden entries and
`.gitignore` matches.
Branch names count too (“origin forward slash main” → `origin/main`).

Aria also extracts project terms appearing in two or more text files (such as
`parakeet-rs`, `Kokoro`, `SileroVad`), skipping ordinary English words. With
Parakeet, top terms and file names also guide recognition. Parakeet can
mistake similar-sounding words for a project name. If two spellings share a
spoken form (`aria-stt` and `Aria-STT`), Aria won't pick one over the other.

Names refresh while you dictate, at most every 30 seconds. To refresh now:

```sh
aria vocabulary refresh "$PWD"
```

## Add your own words

Your dictionary holds words to always spell your way. On a Mac, type a word in
[the search bar](./search-bar.md) and press **⌘D** to add it, or choose
**Dictionary…** and press **⌘⌫** to remove one. In a terminal:

```sh
aria vocabulary add Adzviser
```

Use `aria vocabulary list` and `aria vocabulary remove`, or edit
`~/.aria/vocabulary/dictionary.txt` (`#` starts a comment, and any invalid line
disables the file). [Memory](./memory.md) can learn misheard words.

## Read the status

Run `aria vocabulary status "$PWD"` (or omit the folder for your chosen one):

| Status | Means | Do |
|---|---|---|
| `Ready` | Names are in use | Nothing |
| `Refreshing` | Folder is being read | Check again |
| `Stale` | Previous names stay in use | Dictate there, or refresh |
| `partial`, `TooLarge` | Too many names or unreadable | Pick a smaller folder |
| `Unavailable` | No names yet, or evicted | Dictate there, or refresh |
| `Disabled` | Off, or no folder chosen | Pass a folder, or turn on |

## Turn it off

Turn off **Use project vocabulary** in **Settings → Recognition** to disable
both project file names and extracted terms, or run:

```sh
aria settings set dictation.vocabulary.enabled off
```

Your dictionary words still apply. Use `aria dictate --no-project` for one
dictation, or `aria vocabulary forget "$PWD"` to drop cached names. See the
[CLI reference](./cli.md#vocabulary-and-voices) for all `aria vocabulary`
commands.

Next, set up [voice profiles](./speaker-verification.md), so dictation types
only your voice.
