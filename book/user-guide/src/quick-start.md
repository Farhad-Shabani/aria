{{#title Install and set up Aria on macOS and Linux - Aria User Guide}}

# Quickstart

Install Aria on a Mac or a Linux PC, set it up, and dictate your first sentence.

## Install

<div class="platform-tabs">

### Install on a Mac {#mac}

<p class="requires">macOS 15 or later</p>

<a class="download-button" href="https://github.com/Farhad-Shabani/aria/releases/latest/download/Aria.dmg">Download Aria<span>Apple silicon</span></a>

Open `Aria.dmg`, drag Aria to Applications, then open it. Its icon appears in
the menu bar, and setup opens.

To install from Terminal instead, run:

```sh
curl -fsSL https://ariavoice.dev/install.sh | bash
```

Or use [Homebrew](https://brew.sh), then open Aria:

```sh
brew install --cask farhad-shabani/tap/aria
```

### Install on Linux {#linux}

<p class="requires">64-bit Intel or AMD · systemd · ALSA</p>

To install, run:

```sh
curl -fsSL https://ariavoice.dev/install.sh | bash
```

The installer asks to give Aria keyboard access, so it can hear the Aria key.
**With keyboard access, every program you run can read every key you press and
control your keyboard and mouse.** Aria itself only reads. Answer **y** and
enter your password to allow it. To add it later, run `aria doctor`.

Setup starts when the install ends.

You can also download `aria-linux-x86_64.tar.gz` from
[GitHub Releases](https://github.com/Farhad-Shabani/aria/releases) yourself. To
check that Aria's release workflow built it, use
[GitHub CLI](https://cli.github.com) 2.67 or later:

```sh
gh attestation verify aria-linux-x86_64.tar.gz \
  --repo Farhad-Shabani/aria \
  --signer-workflow Farhad-Shabani/aria/.github/workflows/release.yml
```

</div>

## Set up

Setup downloads a speech model, asks for access, and lets you try dictation. The
defaults work well, and you can change them later.

<div class="platform-tabs">

### Set up on a Mac {#setup-mac}

1. **Welcome to Aria:** click **Continue**.
2. When macOS asks, enter your password to add the `aria` command, or click
   **Cancel**.
3. **Allow Access:** click **Open System Settings**, then turn on **Aria**.
4. **Set Up Your Voice:** type your name, click **Record**, and read five
   sentences aloud.
5. **Try Dictation:** tap **right Option (⌥)**, speak, then tap it again.
6. **Use Your iPhone and Apple Watch:** click **Pair Your iPhone**, or **Not
   Now**.
7. **Open Aria:** click **Done**.

At **Try Dictation**, you should see your words appear.

- **Customize…** on the first screen picks a different speech model.
- If macOS asks for the microphone, click **Allow**.
- Your voice lets Aria tell you from other speakers. To add it later, see
  [Voice profiles](./speaker-verification.md).
- To pair later, see [Connect devices](./connect-devices.md).

[Permissions](./permissions.md) says what each permission is for.

### Set up on Linux {#setup-linux}

Setup asks its questions in the terminal:

1. **Speech model:** press **Enter**.
2. **Text to speech:** press **Enter**.
3. **Download:** press **Enter** for each model.
4. **Your voice:** press **Enter**, type your name, then read the sentences
   aloud.
5. **Try it:** press **Enter**, then speak.

You should see `heard:` followed by your words.

</div>

## Run setup again

Setup lets you choose speech models and downloads them. On a Mac, open **Aria
Setup** in **Settings → General**. In a terminal, or to resume a download that
stopped, run:

```sh
aria setup
```

To check your install, run `aria doctor`.

## Update or remove

On a Mac, choose **Check for Updates…** from the menu bar menu. On Linux, run
the install command again. With Homebrew, run:

```sh
brew upgrade --cask --greedy aria
```

To remove Aria:

```sh
curl -fsSL https://ariavoice.dev/install.sh | bash -s -- --uninstall
```

Your settings, history, and models stay in `~/.aria`.

Next, learn the Aria key in [Use Aria](./use-aria.md).
