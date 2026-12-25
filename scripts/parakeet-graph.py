#!/usr/bin/env -S uv run --script
# /// script
# dependencies = ["onnx==1.24.0", "onnxruntime==1.32.0"]
# ///
"""Simplify Parakeet's encoder graph into crates/aria-stt/src/parakeet/encoder-graph.onnx.

Folds constants and removes the input shapes. The result reads the same weights.
`encoder-model.onnx.data` must sit beside the graph.

Usage: scripts/parakeet-graph.py <model folder>/encoder-model.onnx
"""

import hashlib
import sys
import tempfile
from pathlib import Path

import onnx
import onnxruntime

PARAKEET = Path(__file__).parent.parent / "crates/aria-stt/src/parakeet"

source = Path(sys.argv[1]).resolve()
digest = hashlib.sha256(source.read_bytes()).hexdigest()
if digest not in (PARAKEET / "graph.rs").read_text():
    sys.exit(f"{source} is not the graph that SIMPLIFIED_FROM in graph.rs names")

model = onnx.load(source, load_external_data=False)
for graph_input in model.graph.input:
    graph_input.type.tensor_type.ClearField("shape")

weights = source.parent / "encoder-model.onnx.data"
# ONNX Runtime reads external weights only from the graph's own folder.
with tempfile.TemporaryDirectory(dir=source.parent) as folder:
    shapeless = Path(folder) / "shapeless.onnx"
    folded = Path(folder) / "folded.onnx"
    (Path(folder) / weights.name).hardlink_to(weights)
    onnx.save(model, shapeless)

    options = onnxruntime.SessionOptions()
    options.graph_optimization_level = onnxruntime.GraphOptimizationLevel.ORT_ENABLE_BASIC
    options.optimized_model_filepath = str(folded)
    onnxruntime.InferenceSession(shapeless, options, providers=["CPUExecutionProvider"])
    simplified = folded.read_bytes()

# Joining two serialized messages merges them. A test looks for this digest.
origin = onnx.StringStringEntryProto(key="simplified_from", value=digest)
simplified += onnx.ModelProto(metadata_props=[origin]).SerializeToString()
(PARAKEET / "encoder-graph.onnx").write_bytes(simplified)
print("simplified from", digest)
