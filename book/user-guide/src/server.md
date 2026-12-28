{{#title Recognize speech on your own server - Aria User Guide}}

# Speech server

Run the speech model on a computer of your own, such as a home server, while
your Mac or Linux desktop records and types. Your desktop then needs no speech
model.

**Your audio goes to the server, encrypted on the way.** The person who runs the
server can hear your audio and read the text. See
[Privacy](./privacy.md#server-inference).

## Start the server

On the server, choose a local speech model in `~/.aria/settings.toml`, then run:

```sh
aria serve --bind 0.0.0.0:9851
```

The server reads the model once, so restart `aria serve` after you change the
model.

## Pair your desktop

1. In another terminal on the server, create an invitation. Replace
   `SERVER` with an address your desktop can reach:

   ```sh
   aria remote invite --endpoint https://SERVER:9851
   ```

2. Copy the invitation. **Keep it private.** It works once, within 60 seconds.
3. On a Mac, click **Pair…** in **Settings → Recognition**, then **Paste
   Invitation**. Check the address and click **Pair**.
4. Turn on **Recognize speech on your server**.

On Linux, run `aria remote pair`, paste the invitation, and press **Ctrl-D**.
Then run `aria setup --server`.

You should see your next dictation work as before, with no restart.

## What uses it

Dictation, spoken requests, dictations from your iPhone or Apple Watch, and
[transcribing again](./history.md#retry) all use the server. Whether text types
while you speak depends on the server's model. If the server can't be reached,
the dictation stops, with no local fallback.

Reading aloud, the wake word, and voice profiles stay on your desktop.
Aria transcribes [calls](./transcribe-calls.md) and
[videos](./transcribe-system-audio.md) on your Mac.

## Switch back

Turn off **Recognize speech on your server**, or run `aria setup --local`. Your
local model keeps its settings, and downloads again if it's gone.

## Unpair

Turn off **Recognize speech on your server** and click **Forget…**, or run `aria
remote forget`. You must switch back to local recognition before you pair again.

Forgetting doesn't stop the server from trusting your desktop. To block your
desktop, run this on the server:

```sh
aria remote revoke FINGERPRINT
```

**Forget…** can copy this command. Otherwise, use the fingerprint that `aria
remote pair` printed.

If revoking reports a storage error, fix it and revoke again before you restart
the server.

Next, [chat with an assistant](./chat.md).
