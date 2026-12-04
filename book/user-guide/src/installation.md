{{#title Install Aria on macOS and Linux - Aria User Guide}}

# Install Aria

Download Aria from the
[latest release](https://github.com/Farhad-Shabani/aria/releases/latest).
Releases run on Apple silicon Macs with macOS 15 or later, and on x86_64 Linux.

## Mac

Run the installer:

```sh
curl -fsSL https://ariavoice.dev/install.sh | bash
```

The installer checks the download, its signature, and Apple's notarization.
It installs Aria in Applications and opens it. If Homebrew already manages
Aria, the installer stops and names the Homebrew command to run instead.

Aria appears in the menu bar and opens its setup window. **Continue** uses the
defaults. **Customize…** lets you choose engines and models.

When setup finishes, Aria asks for your password to add the `aria` command to
the terminal. Skip it if you only use the menu bar app. **Aria Setup** in
**Settings → General** asks again later.

If you can't enter an administrator password, add this line to `~/.zshrc`
instead:

```sh
export PATH="/Applications/Aria.app/Contents/Helpers:$PATH"
```

### Install with Homebrew

With [Homebrew](https://brew.sh), this installs Aria and links the `aria`
command:

```sh
brew install --cask farhad-shabani/tap/aria
```

If Aria is already in Applications, add `--force` to replace it. Then open Aria
to finish setup.

### Install from the disk image

1. Download [Aria.dmg](https://github.com/Farhad-Shabani/aria/releases/latest/download/Aria.dmg).
2. Open it and drag **Aria** to **Applications**.
3. Open Aria from Applications to finish setup.

Continue to [Mac dictation](./macos.md).

## Linux

Run:

```sh
curl -fsSL https://ariavoice.dev/install.sh | bash
```

The installer checks the download, installs the `aria` command in
`~/.local/bin`, and starts [setup](#setup). If it reports that `~/.local/bin`
is not on your `PATH`, add it in your shell's startup file.

To check that Aria's release workflow built a file you downloaded, use
[GitHub CLI](https://cli.github.com) 2.67 or newer:

```sh
gh attestation verify aria-linux-x86_64.tar.gz \
  --repo Farhad-Shabani/aria \
  --signer-workflow Farhad-Shabani/aria/.github/workflows/release.yml
```

Before setup, the installer offers a udev rule so the hotkey can read your
keyboard. Installing it asks for your password. See
[Linux dictation](./linux.md#permissions) for what it allows.

Aria needs a systemd user session for its background service and ALSA
(`libasound2`) for audio. The service starts and stops with your graphical
session through `graphical-session.target`. GNOME and KDE Plasma start that
target. On a desktop that doesn't, start the service from your session's
autostart:

```sh
systemctl --user import-environment DISPLAY WAYLAND_DISPLAY
systemctl --user start aria-daemon
```

For speech output, install a system voice:

```sh
sudo apt-get install espeak-ng
```

Continue to [Linux dictation](./linux.md).

## Setup

The Mac app and the Linux installer both start setup. To run it again:

```sh
aria setup
```

Keep the default **Parakeet** engine. Setup
downloads the model for the engine you choose and shows its size first.
Parakeet (MLX) is the exception: it needs its own Python and downloads its
model on first use.

The system voice needs no model. You can leave optional features at their
defaults.

You only need a Claude Code or Codex account if you want to use
[Chat](./chat.md) or [Prompts](./prompts.md). Choose your assistant later
in **Settings → General → Assistant**, or from the
[terminal](./settings.md#assistant).

Setup saves `~/.aria/settings.toml`, downloads the models you select, and
starts Aria's background service if it isn't running. If a model download is
interrupted, rerun setup to resume it.

Setup restarts a running service only when it must: the `aria` program
changed, the service's own file changed, or you changed a setting that
applies after a restart. Setup prints the reason. It doesn't restart while
Mac Audio transcribes. It stops with exit code 79 instead, so stop the
transcription and run setup again.

To check the result:

```sh
aria doctor
```

Doctor reports settings, model-path, and service problems. It doesn't
record audio to test microphone permission.

### Switch the speech model

To change only the speech model, name it. Setup keeps your other choices,
downloads the model if it isn't on disk, and switches without restarting the
service:

```sh
aria setup --stt moonshine
```

The names are the ones `stt.backend` takes. For Parakeet (MLX), run
`aria setup` instead. To recognize speech on your own server, see
[Server inference](./settings.md#server-inference).

### Download a model

To download one model and change nothing else, name it. The background service
keeps running, and each feature finds the model the next time it needs it:

```sh
aria models download speaker
```

`aria models list` shows the names.

### Free model space

A model stays on disk after you switch engines. On a Mac, delete one in
**Settings → General → Storage**. In Terminal, see each model and
remove one you no longer use:

```sh
aria models list
aria models remove parakeet
```

Aria keeps a model your settings still use. Setup downloads a removed
model again if you choose its engine later.

## Update or remove

On a Mac, Aria offers new releases itself. Choose **Check for Updates…** from
its menu to check now, or set automatic checks and installs in
**Settings → About**. With Homebrew, run `brew upgrade --cask --greedy aria`,
because Aria updates itself and a plain `brew upgrade` skips it.

On Linux, rerun the install command to update. It keeps your setup answers
and downloads no models. Run `aria setup` to change them.

If you used the installer, remove Aria on a Mac or on Linux with:

```sh
curl -fsSL https://ariavoice.dev/install.sh | bash -s -- --uninstall
```

The installer prints the `sudo` command for anything only an administrator can
remove, such as the `aria` command on a Mac.

Without the installer, quit Aria and move it to the Trash, or run
`brew uninstall --cask aria`. The `aria` command stays behind. Remove it with
`sudo rm /usr/local/bin/aria`.

Removing Aria leaves `~/.aria`, models included, in place. To delete saved
dictations, use the [history controls](./history.md#delete) first.

## Build from source

To build Aria yourself, follow
[Build from source](https://github.com/Farhad-Shabani/aria#build-from-source) in the README.
`just app` builds the Mac app into `clients/build/mac/Build/Products/Release/`.
A source build runs from its checkout, so keep that folder in place.
