#!/usr/bin/env bash
set -euo pipefail

base=${1:-}
commit=${2:-}
suite=${3:-full}
root=$PWD
bench="$root/target/release/aria-bench"
measure=false
if [ ! -d "$base" ] && { [ -n "$base" ] || [ -n "$commit" ]; }; then
    if [ -e "$base" ] || [ -L "$base" ] || [ -z "$commit" ]; then
        echo "error: no run folder at $base" >&2
        exit 1
    fi
    if ! git cat-file -e "$commit^{commit}" 2>/dev/null; then
        git fetch --quiet --no-tags --depth 1 origin "$commit"
    fi
    manifest="$(git ls-tree --name-only "$commit" -- crates/aria-bench-driver/Cargo.toml)"
    if [ -n "$manifest" ]; then
        measure=true
    else
        echo "warning: $commit predates the speech bench" >&2
        base=
    fi
fi

mkdir -p build
run="$(mktemp -d "$root/build/accuracy.XXXXXXXX")"
echo "Accuracy results in $run" >&2
if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "directory=$run" >> "$GITHUB_OUTPUT"
fi

"$bench" stt corpus build librispeech
full="$root/build/corpora/librispeech"
sample="$run/librispeech-pr"
case "$suite" in
    full) corpora=("$full") ;;
    pr) corpora=("$sample") ;;
    both) corpora=("$full" "$sample") ;;
    *) echo "unknown accuracy suite: $suite" >&2; exit 1 ;;
esac

# A stored main run contains both corpora. Rescoring checks every readout.
mkdir "$sample"
awk -F '\t' '
    FILENAME == ARGV[1] { wanted[$1] = 1; count++; next }
    {
        id = $1
        sub(/^.*\//, "", id)
        sub(/\.wav$/, "", id)
        if (id in wanted) { print; delete wanted[id]; found++ }
    }
    END { if (!count || found != count) exit 1 }
' crates/aria-bench/corpus/librispeech-pr.txt "$full/manifest.tsv" > "$sample/manifest.tsv" || {
    echo "error: PR recording IDs must be unique and present in LibriSpeech" >&2
    exit 1
}
model="$("$bench" stt model fetch parakeet)"

run_driver() {
    local IFS=,
    "$bench" stt run --driver HEAD --depth model,pipeline --backend parakeet \
        --model "$model" --device cpu --corpus "${corpora[*]}" --out "$1"
}

# Each checkout owns its build and its exclusive readout cache.
run_base() (
    source="$(mktemp -d)"
    git worktree add --quiet --detach "$source" "$commit"
    trap 'git -C "$root" worktree remove --force "$source"' EXIT
    cd "$source"
    target="$root/target/base-driver"
    ARIA_BENCH_DRIVER_LABEL=HEAD \
    ARIA_BENCH_DRIVER_COMMIT="$(git rev-parse --short HEAD)" \
    ARIA_BENCH_DRIVER_DIRTY=false \
    CARGO_TARGET_DIR="$target" \
        cargo build --locked --release -p aria-bench-driver
    mkdir -p build/drivers/HEAD
    shopt -s nullglob
    cp "$target"/release/aria-bench-driver "$target"/release/*.dylib "$target"/release/*.so build/drivers/HEAD/
    run_driver "$run/measured"
)

if [ "$measure" = true ]; then
    run_base &
    pid=$!
    status=0
    run_driver "$run/candidate" || status=$?
    wait "$pid" || status=$?
    if [ "$status" -ne 0 ]; then exit "$status"; fi
    base="$run/measured"
else
    run_driver "$run/candidate"
fi
results=("$run"/candidate/*.jsonl)
if [ "${#results[@]}" -ne "$((2 * ${#corpora[@]}))" ]; then
    echo "error: expected model and pipeline results for every corpus" >&2
    exit 1
fi
if [ -z "$base" ]; then
    echo "warning: no baseline given, so the accuracy check is skipped" >&2
    exit 0
fi
"$bench" stt score "$base" --corpus "$sample" --out "$run/base"
status=0
for result in "${results[@]}"; do
    "$bench" stt check "$result" \
        --baseline "$run/base/${result##*/}" \
        --max-wer-increase 0.005 \
        || status=$?
done
exit "$status"
