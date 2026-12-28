{{#title Use Aria from the menu bar - Aria User Guide}}

# Menu bar

Available on Mac.

The menu bar icon shows what Aria is doing. Click it to turn the app on or
off, or to open Settings.

## Read the icon

| Icon | What it means |
|---|---|
| <aria-menubar-icon state="ready"></aria-menubar-icon> | Ready. |
| <aria-menubar-icon state="listening"></aria-menubar-icon> | Recording. |
| <aria-menubar-icon state="working"></aria-menubar-icon> | Transcribing, typing, or waiting on your assistant. |
| <aria-menubar-icon state="done"></aria-menubar-icon> | Typed your words, or your assistant replied. |
| <aria-menubar-icon state="transcribing"></aria-menubar-icon> | Transcribing a call or other audio. |
| <aria-menubar-icon state="transcribing-asking"></aria-menubar-icon> | Still transcribing while you answer the question. |
| <aria-menubar-icon state="paused"></aria-menubar-icon> | Transcription is paused. |
| <aria-menubar-icon state="asking"></aria-menubar-icon> | Paused until you answer the question. |
| <aria-menubar-icon state="attention"></aria-menubar-icon> | Something went wrong, or an update is ready. |
| <aria-menubar-icon state="stopped"></aria-menubar-icon> | Stopped, starting, or stopping. |

## Use the menu

At the top of the menu, a switch turns Aria on or off. Beside it, the menu shows
**Running** or **Stopped**, and **Working…** while it switches. If Aria can't
start, the reason shows below.

The menu can also show:

- **Transcribe** followed by the [call's name](./transcribe-calls.md).
- A button to stop the current transcription.
- **Finish Setting Up Aria…**, with the number of steps left.

Below are **Settings…** (**⌘,**), **Check for Updates…**, and **Quit Aria**
(**⌘Q**). When an update is ready, **Check for Updates…** becomes **Update to**,
followed by the version number.

<aria-menu></aria-menu>

## Keep Aria running

Dictation needs the background service. Opening the app starts it, and
**Quit Aria** stops it. To let the service start, turn on **Aria** in
**System Settings → General → Login Items & Extensions → Allow in the
Background**.

To open the app when you log in, turn on **Open at login** in **Settings →
General**.

Next, [change your settings](./settings.md).
