# Third-party notices

## OpenAI Whisper mel filter bank

`src/whisper_candle/melfilters.bytes` is OpenAI Whisper's 80-band mel filter
bank. It is a verbatim copy of the file in
[Candle's Whisper example](https://github.com/huggingface/candle/tree/main/candle-examples/examples/whisper),
which Candle distributes under `MIT OR Apache-2.0`.

Source: <https://github.com/openai/whisper>

```text
MIT License

Copyright (c) 2022 OpenAI

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## Parakeet TDT 0.6B v3

`src/parakeet/encoder-graph.onnx` is a modified copy of the encoder graph of
NVIDIA's [Parakeet TDT 0.6B v3](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3),
under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). It holds no
trained weights.

Ilya Stupakov [exported it to ONNX](https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx),
also under CC BY 4.0. Aria's
[8-bit build](https://huggingface.co/FarhadShabani/parakeet-tdt-0.6b-v3-onnx-w8)
lists its changes to that export. `scripts/parakeet-graph.py` then folded the
constants and removed the input shapes.
