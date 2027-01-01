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
| **TinyASR** | Persian | As you speak | Your own model |
| **Cohere Transcribe** | 14 languages | After recording stops | 3.2 GB |
| **Whisper Tiny** | English | After recording stops | 154 MB |
| **Parakeet (MLX)** | 25 European languages | After recording stops | On first use |

Parakeet detects the language you speak. Whisper Turbo and Cohere Transcribe
follow the [language you choose](#choose-a-language). Cohere Transcribe uses
about 3.3 GB of memory.

Parakeet (MLX) runs only on a Mac. Set `stt.interpreter` to a Python that has
`parakeet-mlx` installed.

Aria can't download a model for TinyASR. To use it, put a Persian TinyASR model
converted to ONNX in `~/.aria/models/tinyasr/fa`. The folder needs
`encoder.onnx`, `decoder.onnx`, `joiner.onnx`, `tokens.txt`, and a
`language.txt` that contains `fa`.

## Choose a language

On a Mac, choose your dictation language in **Settings → Recognition →
Language**. Choose **Automatic** to let Aria detect the language you speak.

Aria keeps your current model if it understands that language. Otherwise,
Aria looks for a model on your Mac that does.

- If Aria finds one, it switches models automatically.
- If not, click **Download** beside the model Aria suggests. You can keep
  dictating in your previous language until the download finishes.

You can also choose **Language** in the [search bar](./search-bar.md#change-a-setting).
If a language shows a download size, press **Return** to open **Recognition**.
Nothing downloads until you click **Download**.

Persian works differently. If TinyASR's model is on your Mac, choosing
**Persian** switches to TinyASR, even if your current model understands Persian.
Aria doesn't switch if `stt.model` names a model of your own.

## Choose a model

On a Mac, open **Settings → Recognition → Speech model** to see which models
understand your language. Models on your Mac appear first.

Under **Download**, you can check each model's size. Choosing a model there
starts the download. Click **Cancel** to stop it.

When an upgrade is available, click **Upgrade** in **Settings → Recognition**.
Your current model keeps working until you upgrade.

Changing models needs no restart. The first dictation after it may wait while
the model loads. Recording starts right away, and typing starts once the model
is ready.

A model that types after recording stops keeps
[**Deliver**](./macos.md#output-and-delivery) at **After recording stops**. Your
own choice comes back when you switch models. While a
[speech server](./server.md) is on, the server picks the model.

In a terminal, `aria setup --stt` checks whether the model understands your
saved language. To switch to English and use Moonshine:

```sh
aria settings set stt.language en
aria setup --stt moonshine
```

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
