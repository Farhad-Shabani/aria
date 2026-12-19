{{#title Dictate from the terminal on macOS and Linux - Aria User Guide}}

# Terminal

`aria dictate` records what you say, then copies or types the text. It works on
a Mac, on Linux, and in scripts. It needs Aria's background service, which
[setup](./quick-start.md) starts.

## Copy a sentence

Run:

```sh
aria dictate --mode copy
```

Say a sentence, then pause. By default, a 1.5-second pause ends the recording
and copies the text. You should be able to paste it anywhere. It replaces what
was on the clipboard.

Without `--mode`, your **Output** setting applies.

## Stop by hand

To keep recording through pauses, add `--toggle`:

```sh
aria dictate --mode copy --toggle
```

To stop, press **Esc** at the stop prompt, or run the command again.
[**Auto-stop**](./macos.md#tap-or-hold) still ends the recording after 10
seconds of silence, by default. To wait 20 seconds instead:

```sh
aria settings set dictation.auto_stop_ms 20000
```

Set `0` to wait for **Esc** or a second run. Any recording stops after 10
minutes, unless you raise `dictation.max_recording_secs`.

## Type into an app

`--mode` sets where the text goes:

| Mode | Does |
|---|---|
| `insert` | Types the text into the app in front |
| `insert-or-copy` | Types it, or copies it if typing can't start |
| `insert-and-submit` | Types it, then presses **Return** |
| `copy` | Copies it |

`--stream` types each part as you speak, where the output and model allow. With
it, no stop prompt shows, and **Ctrl-C** cancels.

On a Mac, the [Aria key](./macos.md) is the easier way to dictate into another
app. A command starts with Terminal in front, so the text goes there unless you
switch apps. Typing needs [**Device Control and Data Access**](./permissions.md)
(**Accessibility** before macOS 27).

With `--stream`, typing waits while you're in another app, except with
`insert-and-submit`. If you stop while away, `insert-or-copy` copies the words
not yet typed.

## Ghostty and tmux

In Ghostty 1.3 or later, and in tmux in iTerm2 or Terminal, Aria pastes the text
without the clipboard. A program in Vim mode then reads it as text, so its
letters don't run as commands. This needs [Automation](./permissions.md)
permission. Without it, Aria types single-line text as keystrokes.

In Ghostty, Aria streams letters when it can identify your tmux pane. If you
switch panes, `--stream` waits for you to return, except with
`insert-and-submit`. If Aria can't identify the pane at the start, it pastes
whole segments instead.

## Save to history

To keep the text in [history](./history.md#dictate-into-history) without typing
it, add `--history-only`.

## On Linux

Text arrives [as it does with the Aria key](./macos.md#on-linux), once you stop,
even with `--stream`. Aria's background service runs with your desktop session,
so it can reach the clipboard and keep copied text there.

Next, [clean up and format](./cleanup.md) what you dictate.
