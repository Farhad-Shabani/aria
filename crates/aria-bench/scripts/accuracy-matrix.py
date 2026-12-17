import json
import sys
from pathlib import Path

run = Path(sys.argv[1])
groups = (run / "groups").read_text().split()
names = {"sample": "Standard", "lead3s": "Noisy lead-in", "librispeech": "Full LibriSpeech"}
print(json.dumps({names[group]: group for group in groups}))
