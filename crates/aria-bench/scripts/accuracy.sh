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

report=
if [ "$#" -gt 3 ]; then
    if [ "$#" -ne 5 ] || [ "$4" != --report ]; then
        echo "usage: accuracy.sh BASE COMMIT SUITE [--report DIR]" >&2
        exit 1
    fi
    run=${5:?missing report folder}
    mkdir -m 700 -- "$run"
    run=$(cd "$run" && pwd)
    report="$run/verdicts.txt"
else
    mkdir -p build
    run="$(mktemp -d "$root/build/accuracy.XXXXXXXX")"
fi
echo "Accuracy results in $run" >&2

full="$root/build/corpora/librispeech"
sample="$run/librispeech-pr"
case "$suite" in
    full) corpora=("$full") ;;
    pr) corpora=("$sample") ;;
    both) corpora=("$full" "$sample") ;;
    *) echo "unknown accuracy suite: $suite" >&2; exit 1 ;;
esac

# A stored main run contains both corpora. Rescoring checks every readout.
"$bench" stt corpus build librispeech-pr --out "$sample"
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
    bash "$root/crates/aria-bench/scripts/build-driver.sh" "$root/target/base-driver"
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
    message="Measured only. No baseline was available for the accuracy check."
    echo "warning: $message" >&2
    if [ -n "$report" ]; then
        echo "$message" > "$report"
    fi
    exit 0
fi
"$bench" stt score "$base" --corpus "$sample" --out "$run/base"

status=0
for result in "${results[@]}"; do
    args=("$result" --baseline "$run/base/${result##*/}" --max-wer-increase 0.005)
    if [ -n "$report" ]; then
        verdict=$("$bench" stt check "${args[@]}" --summary) || status=$?
        echo "${result##*/} ${verdict:-comparison failed}" | tee -a "$report"
    else
        "$bench" stt check "${args[@]}" || status=$?
    fi
done
exit "$status"
