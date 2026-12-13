#!/usr/bin/env bash
set -euo pipefail

workflow=.github/workflows/accuracy.yml
if ! grep -Eq '^  group: .*github\.run_id' "$workflow"; then
    echo "A later push could displace a pending accuracy run before scope runs" >&2
    exit 1
fi
if ! grep -Eq '^ +shared-key: accuracy$' "$workflow"; then
    echo "The Rust cache must keep its accuracy key across job renames" >&2
    exit 1
fi
measurement=$(sed -n '/^  measure:$/,/^    needs:/p' "$workflow")
for label in Base Candidate Standard 'Noisy lead-in' 'Full LibriSpeech'; do
    if [[ $measurement != *"$label"* ]]; then
        echo "Missing accuracy job label: $label" >&2
        exit 1
    fi
done

inputs="$PWD/crates/aria-bench/scripts/accuracy-inputs.sh"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
cd "$fixture"
git init -q

fingerprint() {
    bash "$inputs" "$(git write-tree)"
}

add_input() {
    mkdir -p "$(dirname "$1")"
    touch "$1"
    git add -- "$1"
}

previous=$(fingerprint)
for path in README.md clients/App.swift crates/aria-bench/README.md \
    crates/aria-kit/tests/audio.rs crates/aria-stt/src/whisper/mod.rs \
    crates/aria-platform/src/delivery/macos.rs crates/aria-voice/src/microphone.rs \
    crates/aria-voice/src/system_transcription/mod.rs; do
    add_input "$path"
done
test "$(fingerprint)" = "$previous"

for path in Cargo.lock crates/aria-platform/src/delivery/mod.rs crates/aria-bench/corpus/dictation/project.wav \
    crates/aria-bench/src/speech/score.rs crates/aria-bench-driver/src/job.rs \
    crates/aria-stt/src/parakeet/mod.rs crates/aria-indexer/src/dictionary.rs \
    crates/aria-kit/src/transcription/layer/vocabulary/english.fst \
    crates/aria-bench/src/new_module.rs crates/aria-kit/src/new_module/mod.rs \
    crates/aria-voice/src/history.rs crates/aria-voice/src/dictation/pipeline.rs; do
    add_input "$path"
    current=$(fingerprint)
    if [ "$current" = "$previous" ]; then
        echo "missing accuracy input: $path" >&2
        exit 1
    fi
    previous=$current
done

echo changed > Cargo.lock
git add -- Cargo.lock
test "$(fingerprint)" != "$previous"
