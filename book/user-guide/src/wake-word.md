{{#title Start dictation with a wake word - Aria User Guide}}

# Wake word

Say a phrase to start dictating, with no key. A model on your computer listens
for it. Then Aria records your sentence, stops when you pause, and types it. The
wake word starts dictation only, never an ask.

**While the wake word is on, your microphone stays open.** Nothing leaves your
computer to detect the phrase. Dictations it starts follow your
[history](./history.md) setting.

## Before you start

Aria ships no wake word model. You need an openWakeWord model trained on your
phrase, plus its `melspectrogram.onnx` and `embedding_model.onnx` files.

## Turn it on

1. Put the three files in `~/.aria/models/wakeword`, with your model named
   `aria.onnx`. The model sets the phrase, not its file name.
2. Add these lines to `~/.aria/settings.toml`:

   ```toml
   [wake]
   enabled = true
   backend = "openwakeword"
   model = "~/.aria/models/wakeword/aria.onnx"
   threshold = 0.5
   ```

3. Restart Aria's background service, then check the wake word:

   ```sh
   aria service stop
   aria service start
   aria wake status
   ```

You should see `listening`. Click in a text field and say your phrase, then
your sentence. Pause or tap the Aria key to stop. Aria then uses your
[**Output**](./macos.md#output-and-delivery) setting to type or copy the text.
On your Mac, typing needs [**Device Control and Data Access**](./permissions.md)
(**Accessibility** before macOS 27).

## Tune it

`threshold` takes a value above 0 and up to 1. A higher value needs a closer
match, so it triggers by accident less often, but may miss you. Change it only
after the model and microphone work.

The `livekit` backend works too. Set `backend = "livekit"` and point `model` at
a livekit-wakeword model, such as `hey_livekit.onnx`, which hears “hey livekit”.
Its folder needs `melspectrogram.onnx` and `embedding_model.onnx` too. A model
must match its backend.

## When it fails

`aria wake status` says `listening`, `degraded`, `disabled`, or `stopped`.

- **`degraded`:** run `aria wake log` to see why, and `aria doctor` to check the
  model files.
- **`disabled`:** check `[wake]` in `~/.aria/settings.toml`, then restart the
  service.

To find the problem, run the wake word in the foreground instead of the service:

```sh
aria service stop
aria wake run
```

Press **Ctrl-C** to stop it, then run `aria service start`. The Aria key keeps
working, even when the wake word fails.

To turn the wake word off, run `aria settings set wake.enabled off` and restart
the service. That doesn't close a microphone that's already open. To close it,
run `aria service stop`.

Next, tune how Aria hears you, starting with the
[speech model](./speech-model.md).
