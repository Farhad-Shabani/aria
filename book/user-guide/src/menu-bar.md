{{#title Use Aria from the menu bar - Aria User Guide}}

# Menu bar

Available on Mac.

The icon in the menu bar shows what Aria is doing. Click it to turn Aria on or
off, or to open Settings.

## Read the icon

| Icon | What it means |
|---|---|
| <aria-menubar-icon state="ready"></aria-menubar-icon> | Ready. |
| <aria-menubar-icon state="listening"></aria-menubar-icon> | Recording. |
| <aria-menubar-icon state="working"></aria-menubar-icon> | Transcribing, typing, or waiting on your assistant. |
| <aria-menubar-icon state="done"></aria-menubar-icon> | Typed your words, or your assistant replied. |
| <aria-menubar-icon state="transcribing"></aria-menubar-icon> | Transcribing your Mac's audio. |
| <aria-menubar-icon state="attention"></aria-menubar-icon> | Something went wrong, or an update is ready. |
| <aria-menubar-icon state="stopped"></aria-menubar-icon> | Stopped, starting, or stopping. |

## Use the menu

At the top of the menu, a switch turns Aria on or off. Beside it, the menu shows
**Running** or **Stopped**, and **Working…** while it switches. If Aria can't
start, the menu shows the reason, or **Finish Setting Up Aria…** with what to
fix. Aria starts once you fix it.

The menu can also show:

- **Transcribing your Mac's audio**, with a button to stop it.
- Why Aria couldn't transcribe your Mac's audio, with a button to dismiss it.
- **Finish Setting Up Aria…**, with the number of steps left.

Below are **Settings…** (**⌘,**), **Check for Updates…**, and **Quit Aria**
(**⌘Q**). When an update is ready, **Check for Updates…** becomes **Update to**,
followed by the version number.

<aria-menu></aria-menu>

## Keep Aria running

Dictation needs Aria's background service. Opening Aria starts it, and **Quit
Aria** stops it. It can start only while **Aria** is on in **System Settings →
General → Login Items & Extensions → Allow in the Background**.

To start Aria when you log in, turn on **Open at login** in **Settings →
General**.

Next, change how Aria works in [Settings](./settings.md).
