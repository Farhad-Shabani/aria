#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

base=${1:-}
commit=${2:-}
suite=${3:-full}
root=$PWD
bench="$root/target/release/aria-bench"
measure_base=false
if [ -d "$base" ]; then
    short_results=("$base"/short/*.jsonl)
    if [ "${#short_results[@]}" -lt 2 ]; then
        echo "error: expected short and lead3s results in $base/short" >&2
        printf 'Remeasure the base commit with just accuracy-check "" COMMIT %q\n' "$suite" >&2
        exit 1
    fi
elif [ -n "$base" ] || [ -n "$commit" ]; then
    if [ -e "$base" ] || [ -L "$base" ] || [ -z "$commit" ]; then
        echo "error: no run folder at $base" >&2
        exit 1
    fi
    if ! git cat-file -e "$commit^{commit}" 2>/dev/null; then
        git fetch --quiet --no-tags --depth 1 origin "$commit"
    fi
    manifest="$(git ls-tree --name-only "$commit" -- crates/aria-bench-driver/Cargo.toml)"
    if [ -n "$manifest" ]; then
        measure_base=true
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
    small|both)
        lists=$(bash crates/aria-bench/scripts/accuracy-inputs.sh --lists)
        sample="$root/build/accuracy-corpora/$lists/librispeech-small"
        "$bench" stt corpus build librispeech-small --out "$sample"
        corpora=("$sample")
        if [ "$suite" = both ]; then corpora=("$full" "$sample"); fi
        ;;
    *) echo "unknown accuracy suite: $suite" >&2; exit 1 ;;
esac

corpus_list=$(IFS=,; echo "${corpora[*]}")
short="$root/build/corpora/short"
"$bench" stt corpus build short --out "$short"
lead="$run/lead3s"
"$bench" stt corpus build lead3s --from "$short" --out "$lead"
phrases="$short,$lead"
dictation="$run/dictation"
"$bench" stt corpus build dictation --out "$dictation"
model="$("$bench" stt model fetch parakeet)"

common=(stt run --driver HEAD --backend parakeet --model "$model" --device cpu)

record_time() {
    local elapsed=$((SECONDS - $2))
    echo "$1 took ${elapsed}s" >&2
    if [ -n "$report" ]; then
        echo "| $1 | ${elapsed} s |" >> "$run/timings.md"
    fi
}

run_driver() {
    local -a args=("${common[@]}" --progress-label "$1")
    "$bench" "${args[@]}" --depth model,pipeline --corpus "$corpus_list" --out "$2"
    "$bench" "${args[@]}" --depth pipeline --corpus "$phrases" --out "$2/short"
    "$bench" "${args[@]}" --depth pipeline,vocabulary,cleaned --corpus "$dictation" --out "$2/dictation"
}

run_base() (
    checkout="$(mktemp -d)"
    git worktree add --quiet --detach "$checkout" "$commit"
    trap 'git -C "$root" worktree remove --force "$checkout"' EXIT

    start=$SECONDS
    # Clean before switching checkouts so Cargo can identify every candidate workspace crate.
    if [ -f target/CACHEDIR.TAG ]; then
        mkdir "$checkout/target"
        cp -Rp target/CACHEDIR.TAG target/release "$checkout/target/"
        cargo clean --locked --workspace --release --target-dir "$checkout/target"
    else
        echo "No Cargo cache tag. Building the base from scratch." >&2
    fi
    cd "$checkout"
    bash "$root/crates/aria-bench/scripts/build-driver.sh"
    record_time "Base build" "$start"
    start=$SECONDS
    run_driver Base "$run/measured"
    record_time "Base benchmark" "$start"
)

if [ "$measure_base" = true ]; then
    run_base
    base="$run/measured"
elif [ -n "$base" ]; then
    echo "Base · reusing saved results from $base" >&2
fi
if [ -n "$base" ]; then
    "$bench" stt score "$base" --corpus "$corpus_list" --out "$run/base"
    "$bench" stt score "$base/short" --corpus "$phrases" --out "$run/base/short"
    "$bench" stt score "$base/dictation" --corpus "$dictation" --out "$run/base/dictation"
fi

start=$SECONDS
run_driver Candidate "$run/candidate"
spoken=("$run"/candidate/*.jsonl "$run"/candidate/short/*.jsonl)
written=("$run"/candidate/dictation/*.jsonl)
if [ "${#spoken[@]}" -ne "$((2 * ${#corpora[@]} + 2))" ] || [ "${#written[@]}" -ne 3 ]; then
    echo "error: missing accuracy results" >&2
    exit 1
fi
prose="$run/prose"
"$bench" stt corpus build prose --out "$prose"
"$bench" "${common[@]}" --progress-label Candidate --depth pipeline --application com.apple.Notes --corpus "$prose" --out "$run/candidate/prose"
record_time "Candidate benchmark" "$start"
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
        check "$result" --baseline "$run/base/${result#"$run/candidate/"}" --max-wer-increase 0.005
    done
    for result in "${written[@]}"; do
        check "$result" --baseline "$run/base/dictation/${result##*/}" --check-written
    done
fi
exit "$status"
