{{#title Read text aloud with aria say - Aria User Guide}}

# Read aloud

`aria say` reads text aloud on your computer, in a voice you choose. On Linux,
Aria's background service must be running.
[Setup](./quick-start.md#run-setup-again) starts it.

## Read a sentence

Run:

```sh
aria say "Hello from Aria."
```

You should hear the sentence from your speakers. The command ends when the
sentence does. Running `aria say` again cuts off the sentence playing. To stop
reading, run `aria say --stop` in another terminal.

To keep private text off the command line, where other users of your computer
could see it, read it from a file instead:

```sh
aria say < note.txt
```

## Change the speed

To read faster or slower once, add `--rate`, a multiplier from 0.25 to 4:

```sh
aria say --rate 1.2 "A little faster."
```

To change the usual speed, use **Speaking rate** in **Settings → General**, or
run:

```sh
aria settings set tts.rate 1.2
```

## Choose a voice

By default, Aria reads with your Mac's own voices, or with `espeak-ng` or
`espeak` on Linux. To list your Mac's voices:

```sh
say -v '?'
```

To read with one of them once, add `--voice`:

```sh
aria say --voice Samantha "Hello."
```

With Kokoro, `--voice` takes a Kokoro voice instead.

## Use Kokoro

Kokoro is a voice model that runs on your computer. To download it, run `aria
setup` and choose Kokoro. It reads English only. On Linux, setup offers Kokoro
when it finds no system voice.

If you already have the model and voices file, set their paths in your settings
file:

```toml
[tts]
backend = "kokoro"

[tts.kokoro]
model = "~/.aria/models/kokoro/kokoro.onnx"
voices = "~/.aria/models/kokoro/voices.bin"
voice = "af_heart"
```

The voice must exist in the voices file. Then
[restart Aria](./settings.md#apply-changes) and read a sentence again.

To fall back to the system voice when Kokoro or audio output can't start, add
`fallback = "system"` under `[tts]`, then restart Aria.

If nothing plays, see [No speech output](./troubleshooting.md#no-speech-output).
Next, start dictation from [Raycast](./raycast.md).
