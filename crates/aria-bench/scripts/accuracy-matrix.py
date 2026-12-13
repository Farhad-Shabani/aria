import json
import sys
from pathlib import Path

run = Path(sys.argv[1])
groups = (run / "groups").read_text().split()
names = {"sample": "Standard", "lead3s": "Noisy lead-in", "librispeech": "Full LibriSpeech"}
roles = {"candidate": "Candidate"}
if (run / "baseline").read_text().strip() == "measured":
    roles["measured"] = "Base"

measurements = {
    f"{label} / {names[group]}": {"role": role, "group": group}
    for group in groups
    for role, label in roles.items()
}
print(json.dumps(measurements))
