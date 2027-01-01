{{#title Choose a speech model - Aria User Guide}}

# Speech model

A speech model turns what you say into text, on your computer. Parakeet is the
default.

## Supported models

| Model | Languages | Types text | Download |
|---|---|---|---|
| **Parakeet** | 25 European languages | As you speak | 802 MB |
| **Whisper Turbo** | 100 languages | As you speak | 875 MB |
| **Nemotron** | English | As you speak | 2.5 GB |
| **Moonshine** | English | As you speak | 67 MB |
| **Cohere Transcribe** | 14 languages | After recording stops | 3.2 GB |
| **Whisper Tiny** | English | After recording stops | 154 MB |
| **Parakeet (MLX)** | 25 European languages | After recording stops | On first use |

Parakeet detects the language you speak. Whisper Turbo and Cohere Transcribe
follow the [language you choose](#choose-a-language). Cohere Transcribe uses
about 3.3 GB of memory.

Parakeet (MLX) runs only on a Mac. Set `stt.interpreter` to a Python that has
`parakeet-mlx` installed.

## Choose a language

On a Mac, open **Settings → Recognition** and choose the language you speak
under **Language**. **Automatic** lets the model detect the language. Your Mac's
own languages come next.

If your model doesn't understand the language, Aria switches to one on your Mac
that does. If you have none, Aria names one. Click **Download** to get it. Your
old language and model keep working until the download finishes.

Going back to your old language keeps the new model. To change it, choose
another under **Speech model**.

## Choose a model

On a Mac, open **Settings → Recognition → Speech model**. The list shows your
current model and the models that understand your language. Models on your Mac
come first. The rest sit under **Download**, with their size.

Choosing a model that isn't on your Mac downloads it. Your current model works
until the download finishes. **Cancel** stops the download.

When an upgrade is available, click **Upgrade** in **Settings → Recognition**.
Your current model keeps working until you upgrade.

Changing models needs no restart. The first dictation after it may wait while
the model loads. Recording starts right away, and typing starts once the model
is ready.

A model that types after recording stops keeps
[**Deliver**](./macos.md#output-and-delivery) at **After recording stops**. Your
own choice comes back when you switch models. While a
[speech server](./server.md) is on, the server picks the model.

To choose a model in a terminal:

```sh
aria setup --stt moonshine
```

The model must understand your saved language. To change the language first, run
`aria settings set stt.language en`.

Setup keeps your other choices. `aria models list` shows each model, its size,
and what uses it.

## Free disk space

A model stays on disk after you switch away from it. To delete it, click its
trash button in **Settings → General → Storage**, or run `aria models remove
parakeet`. A model your settings use has no trash button and can't be removed.
Choose a deleted model again to download it.

Before deleting Parakeet, check which model
[calls and videos](./transcribe-system-audio.md#speakers-and-model) use.
If they need Parakeet, the next transcription won't start without it.

Next, [choose a microphone](./microphone.md).
