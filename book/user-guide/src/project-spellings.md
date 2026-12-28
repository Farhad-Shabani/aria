{{#title Correct dictation with project vocabulary - Aria User Guide}}

# Project vocabulary

Dictation uses your project's spellings. If your project has a `Cargo.toml`
file, say “cargo dot toml” to type `Cargo.toml`.

Project vocabulary is on by default for dictation, not transcripts. Aria
[reads the contents of project text files](./privacy.md#files-and-folders).

## Project folder

On a Mac, Aria uses the active document's folder. In a terminal, it uses the
current folder of the shell or tmux pane. `aria dictate` uses the folder you
run it from.

Aria looks for the nearest Git repository at or above that folder. If it
finds none, it uses the folder itself. Aria skips your home folder, disk
roots, network volumes and folders owned by other accounts.

On a Mac, a blue line on the [status pill](./status-pill.md) brightens once
project names are ready.

## Choose a folder

Aria uses your chosen folder when the active app doesn't provide one.
On Linux, this applies to every dictation except `aria dictate`.

On a Mac, open **Settings → Recognition** and click **Choose…** beside
**Folder**. Or run these commands from the folder you want:

```sh
aria settings set dictation.vocabulary.dir "$PWD"
aria vocabulary status
```

When the status says `Ready`, try saying a name from the project.

## Which names

Aria uses short file and folder names that contain `.`, `-`, or `_`.
It also picks up branch names and terms that recur across text files.
If Aria misses a name, [add it to your dictionary](#add-your-own-words).

Aria refreshes names as you dictate. To pick up a rename right away, run:

```sh
aria vocabulary refresh "$PWD"
```

## Add your own words

On a Mac, type a word in [the search bar](./search-bar.md) and press **⌘D**.
To remove a word, choose **Dictionary…**, select the word and press **⌘⌫**.

In a terminal, use `aria vocabulary add WORD` or `aria vocabulary remove WORD`.

You can also edit `~/.aria/vocabulary/dictionary.txt` directly. Use one word
per line. Aria skips lines starting with `#`. One invalid line prevents Aria
from loading your changes.

## Read the status

Run `aria vocabulary status "$PWD"` to check the current folder.
Omit `"$PWD"` to check your chosen folder.

| Status | Means | Do |
|---|---|---|
| `Ready` | Names are in use | Nothing |
| `Refreshing` | Folder is being read | Check again |
| `Stale` | Previous names stay in use | Dictate there, or refresh |
| `partial`, `TooLarge` | Too many names or unreadable | Pick a smaller folder |
| `Unavailable` | No names yet, or evicted | Dictate there, or refresh |
| `Disabled` | Off, or no folder chosen | Pass a folder, or turn on |

## Turn it off

On a Mac, turn off **Use project vocabulary** in **Settings → Recognition**.
In a terminal, run:

```sh
aria settings set dictation.vocabulary.enabled off
```

Your dictionary still applies. To skip project names for one dictation,
use `aria dictate --no-project`.

Next, set up [voice profiles](./speaker-verification.md), so dictation types
only your voice.
