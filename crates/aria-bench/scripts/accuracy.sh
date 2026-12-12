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
case "$suite" in
    full)
        "$bench" stt corpus build librispeech
        corpora=("$full")
        ;;
    pr|both)
        lists=$(bash crates/aria-bench/scripts/accuracy-inputs.sh --lists)
        sample="$root/build/accuracy-corpora/$lists/librispeech-pr"
        "$bench" stt corpus build librispeech-pr --out "$sample"
        corpora=("$sample")
        if [ "$suite" = both ]; then corpora=("$full" "$sample"); fi
        ;;
    *) echo "unknown accuracy suite: $suite" >&2; exit 1 ;;
esac

corpus_list=$(IFS=,; echo "${corpora[*]}")
dictation="$run/dictation"
"$bench" stt corpus build dictation --out "$dictation"
model="$("$bench" stt model fetch parakeet)"

common=(stt run --driver HEAD --backend parakeet --model "$model" --device cpu)

run_driver() {
    "$bench" "${common[@]}" --depth model,pipeline --corpus "$corpus_list" --out "$1" || return
    "$bench" "${common[@]}" --depth pipeline,vocabulary,cleaned --corpus "$dictation" --out "$1/dictation"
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
spoken=("$run"/candidate/*.jsonl)
written=("$run"/candidate/dictation/*.jsonl)
if [ "${#spoken[@]}" -ne "$((2 * ${#corpora[@]}))" ] || [ "${#written[@]}" -ne 3 ]; then
    echo "error: missing accuracy results" >&2
    exit 1
fi
prose="$run/prose"
"$bench" stt corpus build prose --out "$prose"
"$bench" "${common[@]}" --depth pipeline --application com.apple.Notes --corpus "$prose" --out "$run/candidate/prose"
prose_results=("$run"/candidate/prose/*.jsonl)
if [ "${#prose_results[@]}" -ne 1 ] || [ ! -f "${prose_results[0]}" ]; then
    echo "error: expected one prose result" >&2
    exit 1
fi

status=0
if [ -z "$base" ]; then
    message="Measured only for LibriSpeech and dictation. The prose check still runs."
    echo "warning: $message" >&2
    if [ -n "$report" ]; then
        echo "$message" > "$report"
    fi
else
    "$bench" stt score "$base" --corpus "$corpus_list" --out "$run/base"
    "$bench" stt score "$base/dictation" --corpus "$dictation" --out "$run/base/dictation"
fi

check() {
    local result=$1 verdict
    if [ -n "$report" ]; then
        verdict=$("$bench" stt check "$@" --summary) || status=$?
        echo "${result##*/} ${verdict:-comparison failed}" | tee -a "$report"
    else
        "$bench" stt check "$@" || status=$?
    fi
}
check "${prose_results[0]}" --exact-written
if [ -n "$base" ]; then
    for result in "${spoken[@]}"; do
        check "$result" --baseline "$run/base/${result##*/}" --max-wer-increase 0.005
    done
    for result in "${written[@]}"; do
        check "$result" --baseline "$run/base/dictation/${result##*/}" --check-written
    done
fi
exit "$status"
