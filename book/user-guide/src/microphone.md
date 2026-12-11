{{#title Choose a microphone for dictation - Aria User Guide}}

# Microphone

Choose which microphone records your dictation, and whether it stays open
between dictations.

## Choose a microphone

On a Mac, choose one in **Settings → Dictation → Microphone**:

| Choice | Records with |
|---|---|
| **Automatic** | Your iPhone while it lends its microphone, otherwise your Mac's default |
| **System Default** | Your Mac's default input |
| A microphone by name | That microphone. While it's unplugged, **Automatic** takes over. |

Aria never uses the iPhone microphone that macOS offers through Continuity. To
record with your iPhone, see [Connect devices](./connect-devices.md).

## Keep microphone open

By default, the microphone stays open between dictations. So a word you say as
you tap the Aria key keeps its start. Only the last second stays in memory.
While the microphone is open, macOS shows it in use.

To release it between dictations, turn off **Keep microphone open** in
**Settings → Dictation**, or run:

```sh
aria settings set dictation.hold_microphone off
```

Recording then starts a moment after you tap, so start talking once you've
tapped. With Bluetooth headphones, such as AirPods, it takes a little longer,
and you might not hear the start sound.

Next, add your project's names with
[Project vocabulary](./project-spellings.md).
