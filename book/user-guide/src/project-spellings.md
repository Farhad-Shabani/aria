{{#title Correct dictation with project vocabulary - Aria User Guide}}

# Project vocabulary

Aria can correct names from the folder you're working in. For example, “aria
dash stt” can become `aria-stt`. Project vocabulary is on by default. To stop
it, see [Turn off or forget](#turn-off-or-forget).

## Choose a folder

Aria reads file and folder names in that folder, never file contents. It
skips hidden files and folders, and anything a `.gitignore` inside the folder
excludes. It keeps a name only when it contains `.`, `-` or `_` and is short
to say. So Aria keeps `Cargo.toml` and `vex16.rs`, and skips `README` and
`icon-1024-dark.png`. Aria keeps these names in memory only, and never
saves them to a file.

When the folder holds a git repository, Aria also reads its branch names, such
as `origin/main`, from git's own files. Then “origin forward slash main” types
`origin/main`. Aria keeps branch names in memory only.

Complete [setup](./installation.md#setup) and keep the background service
running. Then choose a folder in the Mac app or in a terminal. Aria uses it
when the app in front gives no folder, as
[Which folder applies](#which-folder-applies) explains.

On a Mac:

1. Open **Settings → Recognition**.
2. Next to **Folder**, click **Choose…** and choose the folder.

In a terminal in that folder, run:

```sh
aria settings set dictation.vocabulary.dir "$PWD"
aria vocabulary status
```

You should see a line that starts with `Ready`, such as
`Ready: 784 of 784 names`. For other results, see
[Read the status](#read-the-status). Then dictate a name from the folder and
check its spelling. For example, “cargo dot toml” types `Cargo.toml`.

If two names sound the same, such as `aria-stt` and `aria_stt`, Aria corrects
neither.

## Refresh the names

Aria doesn't watch the folder for changes. When you dictate in a project,
Aria reads its names again if it last read them at least 30 seconds ago.
To read them now, as after you add or rename files, run:

```sh
aria vocabulary refresh "$PWD"
aria vocabulary status "$PWD"
```

Refresh runs in the background.

## Which folder applies

`aria dictate` uses the directory you run it from.

On a Mac, dictation with the Aria key uses the app in front:

- In a terminal, it uses the folder of the program in the tab, such as your
  shell or the tmux pane.
- In another app, it uses the folder that holds the front window's document.

When the app in front gives no folder, Aria uses the folder in
`dictation.vocabulary.dir`. On Linux, Aria uses that folder for every
dictation except `aria dictate`. A folder includes the folders inside it.

Aria reads names from the folder's project. That's the nearest folder at or
above it that holds a git repository. When none does, the project is the folder
itself, plus up to 40 repositories one level inside it. Inside a repository,
Aria skips any nested repository, which is a project of its own. Aria never
uses your home folder or the top folder of a disk as a project.

Aria also skips folders on a network volume, such as an SMB or NFS share, and
never looks inside one. A share that stops answering would otherwise stall
dictation.

Aria uses only folders and repositories your account owns. As git does, it
stops looking upward at a folder another account owns.

On a Mac, a thin blue line along the lower half of the status pill's edge shows
that a dictation uses a project's names. The line draws from left to right
while Aria loads the names. Once they're ready, it finishes and turns a little
brighter. A dictation with no project, or with project vocabulary off, shows no
line. Neither does a project where Aria keeps no names.

For a spoken request, `aria ask --project "$PWD"` looks up names in that
folder. It also gives the assistant that folder to work in. The assistant may
send project content to cloud services. Read
[Chat with an assistant](./chat.md) first.

Transcription doesn't use project vocabulary. Live dictation types what you
say in parts and corrects each part on its own. A name split across two parts
may stay unchanged.

## Read the status

`aria vocabulary status "$PWD"` prints the folder's project, then how many
names Aria uses, out of the names it found. For a folder that holds
several repositories, it also shows how many parts are ready, such as
`3 of 5 parts`. Each repository is one part, and the folder's own names are
another.
Without a folder, it checks the folder in `dictation.vocabulary.dir`.

| Status shows | Meaning | What to do |
|---|---|---|
| `Ready` | Aria corrects names from the folder. It uses at most 2,048 from each repository, nearest the top first. | Nothing. |
| `Refreshing` | Aria is reading the folder. | Run `aria vocabulary status` again. |
| `partial` | Aria stopped at a limit, or skipped a folder it couldn't read. It kept the names nearest the top. | To include deeper names, choose a smaller folder. |
| `TooLarge` | The folder's names don't fit Aria's limits. | Choose a smaller folder. |
| `Stale` | Aria corrects with names it read earlier, while it rebuilds them for your changed dictionary or after a refresh failed. | Run `aria vocabulary status "$PWD"` again. |
| `Unavailable` | Aria holds no names for the project. It hasn't read them yet, or it dropped them to free memory. | Dictate in the folder, or run `aria vocabulary refresh "$PWD"`. |
| `Disabled` | Project vocabulary is off, or you passed no folder and `dictation.vocabulary.dir` is empty. | Pass a folder, or turn project vocabulary on. |

## Turn off or forget

To stop corrections, run
`aria settings set dictation.vocabulary.enabled off`. To skip corrections for
one dictation, run `aria dictate --no-project`.

To drop the names Aria keeps for a folder's project:

```sh
aria vocabulary forget "$PWD"
```

Aria keeps names only in memory, so stopping Aria's background service drops
them too. The next dictation in that project reads its names again, so turn off
project vocabulary first if you don't want that. For how Aria stores other
content, read [Privacy](./privacy.md).
