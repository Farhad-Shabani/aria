{{#title Troubleshoot Aria setup and dictation - Aria User Guide}}

# Troubleshooting

Run `aria doctor` first to check settings, models, permissions, and the
background service. It doesn't record, so it can't prove microphone access.

## Command not found

On a Mac, open **Settings → General**, click **Open…** beside **Aria Setup**,
and finish setup to add the `aria` command. If you can't enter an administrator
password, add this line to `~/.zshrc`:

```sh
export PATH="/Applications/Aria.app/Contents/Helpers:$PATH"
```

On Linux, add `~/.local/bin` to your `PATH` in your shell's startup file. Then
open a new terminal and run `aria --help`.

## Aria won't start

To see whether Aria's background service runs:

```sh
aria service status
```

If it's stopped, run `aria service start`. If it isn't installed, run `aria
setup`. On a Mac, open Aria to start the service.

The service can't start without its speech model. On a Mac, click **Download**
in **Finish Setting Up Aria** in Settings. On Linux, run `aria setup`. Setup
reuses models you already have.

On Linux, GNOME and KDE Plasma start the service with your desktop. On another
desktop, add these lines to your session's autostart:

```sh
systemctl --user import-environment DISPLAY WAYLAND_DISPLAY
systemctl --user start aria-daemon
```

## The Aria key does nothing

On a Mac, check **Device Control and Data Access** (**Accessibility** before
macOS 27) in [Permissions](./permissions.md). If it's on, turn on **Input
Monitoring** too. `aria doctor` names the permission the Aria key still needs.

On Linux, run `aria doctor`. It shows how to give Aria
[keyboard access](./permissions.md#on-linux).

## No recording

Check that your microphone is connected, and see what
[**Settings → Dictation → Microphone**](./microphone.md#choose-a-microphone)
uses. In a terminal, run `aria settings show` and check `dictation.microphone`.

On a Mac, open **System Settings → Privacy & Security → Microphone**. Turn on
Aria, or the app you ran `aria` from, then try again.

## Too quiet

On a Mac, the [status pill](./status-pill.md) says **too quiet** when your
microphone hears nothing louder than a quiet room for the first second. The
recording goes on, so you can fix it as you speak:

- Speak up, or move closer to the microphone.
- Raise the microphone's input volume in **System Settings → Sound**.
- Check that [**Settings → Dictation → Microphone**](./microphone.md#choose-a-microphone)
  uses the microphone you're speaking into.

## No text appears {#no-inserted-text}

Keep the app and its text field in front until the text arrives.

- **On a Mac:** Check **Device Control and Data Access** (**Accessibility**
  before macOS 27) in [Permissions](./permissions.md). If the status pill says
  **no text field**, click into a text field and try again. If a password field
  or Terminal's **Secure Keyboard Entry** is active, macOS blocks typed text.
- **Apps that block typing:** In **Settings → Apps**, set that app's **Output**
  to **Insert, or copy if that fails**, then paste.
- **Test recognition alone:** Run `aria dictate --mode copy` and paste to tell
  typing issues from recognition issues.
- **On Linux:** If Aria copies without pasting, your desktop may lack a remote
  desktop portal, or you declined its dialog. Restart the background service to
  be asked again. If you started the service outside your desktop (such as over
  SSH), restart it from the desktop. Keep it running, or copied text disappears.

## No speech output

Check your output device and volume, then run `aria settings show` to check your
`tts.*` settings (`aria doctor` doesn't check them). Changing `tts.backend` or
model paths needs a [restart](./settings.md#apply-changes).

On Linux, the system voice needs `/usr/bin/espeak-ng` or `/usr/bin/espeak`. For
Kokoro, run `aria setup` again to download its files, or fix their paths, then
[restart Aria](./settings.md#apply-changes).

## Chat can't start

- **Claude Code, Codex, or Antigravity:** Check that your
  [assistant's command](./chat.md#before-you-start) runs in your terminal.
  After installation, [restart Aria](./settings.md#apply-changes).
  Run `aria assistant status` to check whether you need to
  [sign in](./chat.md#sign-in-to-your-assistant).
- **Local Provider:** Check that your model server is running. On a Mac,
  **Settings → General → Assistant** shows its port under **Model Server**.
  On Linux, check `provider.endpoint` in `~/.aria/settings.toml`.
- **Voice vs. text:** Try [a typed request](./chat.md#ask-in-a-terminal) first.
  If typing works but speaking doesn't, check your microphone and speech model.

## Your assistant can't sign in

**`codex login` signs you out of your current Codex account first.** Check
whether you're already signed in before you run it.

If Aria can't sign you in, use your assistant's commands in a terminal:

| Assistant | Check sign-in | Sign in |
|---|---|---|
| Claude Code | `claude auth status` | `claude auth login` |
| Codex | `codex login status` | `codex login` |
| Antigravity | `agy login --status` | `agy login` |

For Antigravity, finish signing in on the computer where `agy` opens the
browser. Aria doesn't offer a device code for Antigravity.

## Transcription fails

On a Mac, open **System Settings → Privacy & Security → Screen & System Audio
Recording**. Turn on Aria, or the app you ran `aria` from. Microphone permission
doesn't cover your Mac's audio.

Check the model transcription uses in
[Speakers and model](./transcribe-system-audio.md#speakers-and-model). If a
transcription stops after it starts, run `aria transcribe status` and check that
audio plays through your Mac.

## Check the log

Run `aria wake log` to see the background service's latest log entries. It works
with the wake word off too. To check `~/.aria/settings.toml` offline, run
`aria settings check`, then [apply any changes](./settings.md#apply-changes).
