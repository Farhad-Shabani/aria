{{#title Change Aria settings on a Mac or in a terminal - Aria User Guide}}

# Settings

Settings changes how Aria looks, listens, and types. Most settings live in
`~/.aria/settings.toml`, so you can also change them in a terminal. To open
Settings on a Mac, choose **Settings…** in the menu bar menu, or press **⌘,**
while Aria is in front.

<aria-settings></aria-settings>

## Find a setting

Type in **Search** at the top of the sidebar. Search matches related words too,
so “AirPods” finds **Microphone**. You can also
[change a setting in the search bar](./search-bar.md#change-a-setting).

| Page | What you set there |
|---|---|
| **Finish Setting Up Aria** | Setup steps left, with a count. It shows only while some remain. |
| **General** | Open at login, the status pill, captions, your assistant, storage |
| **Recognition** | [Language and speech model](./speech-model.md#choose-a-language), **Only type my voice**, project vocabulary, your server |
| **Dictation** | Delivery, output, text cleanup, microphone, auto-stop |
| **Shortcuts** | The Aria key, **Open Aria** (the search bar), and **Ask** |
| **Prompts** | Your [prompts](./prompts.md) and their shortcuts |
| **Apps** | [Per-app settings](./macos.md#per-app-settings) |
| **Privacy** | History, kept audio, the transcripts folder, [calls](./transcribe-calls.md#settings), memory, usage stats |
| **Phone** | Pairing your [iPhone](./connect-devices.md), and whether it can press Return |
| **About** | Your version and updates |

Settings saves each change as you make it.

When you have [usage stats](./privacy.md#usage-stats), click **Aria** at the
top of the sidebar to see them.

## Change a shortcut

On a Mac, choose **Right Option** or **Fn** as the Aria key in **Settings →
Shortcuts**. You can also change or clear the **Open Aria** and **Ask** keys.
**Restore Defaults** puts those two back. On Linux, the Aria key is always right
Alt.

To make **Fn** the Aria key in a terminal:

```sh
aria settings set shortcuts.aria_key fn
```

## Apply changes

Most settings apply to the next dictation or request. A few apply only after a
restart, and Settings then shows **Restart to Apply**. To restart in a terminal,
run:

```sh
aria service stop
aria service start
```

Restart too after you install a tool Aria uses, such as `claude`. On Linux, run
`aria service install` again instead, so the service picks up your new `PATH`.
Do the same if the `aria` binary moves.

## Edit the file

To open the file in your editor, choose **File → Open Settings File** while
Settings is open. To change it in a terminal, use `aria settings`:

```sh
aria settings set dictation.hold_microphone off
aria settings reset dictation.hold_microphone
aria settings show
aria settings check
```

`set` takes `on` or `off` for a switch. `reset` puts a key back to its default.
`show` lists each value, and whether it applies live or after a restart. `check`
reads the file without changing it.

Some keys only work together, so set them in one command:

```sh
aria settings set stt.backend parakeet-mlx stt.interpreter /usr/bin/python3
```

The
[annotated settings file](https://github.com/Farhad-Shabani/aria/blob/main/settings.example.toml)
lists every key. `aria settings schema` prints a JSON Schema for your editor.

If the file isn't valid, Aria keeps your last good settings, and **Finish
Setting Up Aria** names the bad line. If Aria is starting, it waits until you
fix the file.

Next, [dictate into any app](./macos.md).
