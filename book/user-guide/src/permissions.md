{{#title Allow the permissions Aria needs - Aria User Guide}}

# Permissions

Aria asks for these permissions as you set up and use it.

## On a Mac

| Permission | Lets Aria |
|---|---|
| **Microphone** | Hear your dictation or your side of a [call](./transcribe-calls.md) |
| **Device Control and Data Access** | Hear the Aria key, type for you, and read the [call website's address](./privacy.md#calls) |
| **Input Monitoring** | Hear the Aria key, on Macs that need it |
| **Automation** | Paste into [Ghostty and tmux](./terminal-dictation.md#ghostty-and-tmux) |
| **Screen & System Audio Recording** | [Transcribe audio your Mac plays](./transcribe-system-audio.md), such as a call |

Before macOS 27, **Device Control and Data Access** is called **Accessibility**.
macOS asks for **Automation** the first time you dictate into Ghostty or tmux.

If you have VS Code, macOS may ask to let Aria enable an input source. Click
**Allow** to [remove dictated words](./macos.md#cancel-with-esc) there.

Setup shows the permission it's waiting for. It continues once you turn on
**Aria** in System Settings.

If you denied a permission, turn on **Aria** under that permission in **System
Settings → Privacy & Security**.

If Aria isn't listed under **Device Control and Data Access**, click **+** and
choose `/Applications/Aria.app/Contents/Helpers/Aria.app`. In the file picker,
press **⌘⇧G** to type the path.

<aria-system-settings></aria-system-settings>

## On Linux

| Permission | Lets Aria |
|---|---|
| **Keyboard access** | Hear the Aria key |
| **Keyboard control** | Paste into other apps on Wayland |

Keyboard access comes from the udev rule the installer offers. **The rule lets
every program you run read every key and send input.** It covers keyboards,
mice, and touchpads for the logged-in user. Aria only reads them. To add the
rule later, run `aria doctor` and follow its steps.

On Wayland, Aria asks the desktop for keyboard control, and remembers your
answer where the desktop allows. If you decline, the default output copies the
text instead. To be asked again, restart Aria's background service. X11 desktops
need only keyboard access.

Next, see what Aria keeps and sends in [Privacy](./privacy.md).
