#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

root=$PWD
bench="$root/target/release/aria-bench"
full="$root/build/corpora/librispeech"
short="$root/build/corpora/short"

sample_folder() {
    local lists
    lists=$(bash crates/aria-bench/scripts/accuracy-inputs.sh --lists) || return 1
    echo "$root/build/accuracy-corpora/$lists/librispeech-small"
}

record_time() {
    local elapsed=$((SECONDS - $2))
    echo "$1 took ${elapsed}s" >&2
    if [ -n "$report" ]; then
        echo "| $1 | ${elapsed} s |" >> "$run/timings.md"
    fi
}

build_base() (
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
    if [ "$1" = --prepare ]; then
        mkdir "$run/driver"
        cp -R build/drivers/HEAD "$run/driver/"
    else
        measure measured all HEAD
    fi
)

measure() {
    local role=$1 group=$2 driver=$3 start label=Candidate
    local out="$run/$role"
    if [ "$role" = measured ]; then label=Base; fi
    local -a args=(stt run --driver "$driver" --backend parakeet --model "$model" --device cpu --progress-label "$label")
    start=$SECONDS
    case "$group" in
        full)
            "$bench" "${args[@]}" --depth model,pipeline --corpus "$full" --out "$out"
            ;;
        lead3s)
            "$bench" "${args[@]}" --depth pipeline --corpus "$run/lead3s" --out "$out/short"
            ;;
        sample|all)
            local speech phrases
            if [ "$group" = sample ]; then
                speech=$(sample_folder)
                phrases=$short
            else
                speech=$corpus_list
                phrases="$short,$run/lead3s"
            fi
            "$bench" "${args[@]}" --depth model,pipeline --corpus "$speech" --out "$out"
            "$bench" "${args[@]}" --depth pipeline --corpus "$phrases" --out "$out/short"
            "$bench" "${args[@]}" --depth pipeline,vocabulary,cleaned --corpus "$run/dictation" --out "$out/dictation"
            if [ "$role" = candidate ]; then
                "$bench" "${args[@]}" --depth pipeline --application com.apple.Notes --corpus "$run/prose" --out "$out/prose"
            fi
            ;;
        *) echo "unknown accuracy group: $group" >&2; exit 1 ;;
    esac
    record_time "$label $group" "$start"
}

score_base() {
    "$bench" stt score "$1" --corpus "$corpus_list" --out "$run/base"
    "$bench" stt score "$1/short" --corpus "$short,$run/lead3s" --out "$run/base/short"
    "$bench" stt score "$1/dictation" --corpus "$run/dictation" --out "$run/base/dictation"
}

select_suite() {
    local suite=$1
    case "$suite" in
        full) corpora=("$full") ;;
        small|both)
            sample=$(sample_folder)
            corpora=("$sample")
            if [ "$suite" = both ]; then corpora=("$full" "$sample"); fi
            ;;
        *) echo "unknown accuracy suite: $suite" >&2; exit 1 ;;
    esac
    corpus_list=$(IFS=,; echo "${corpora[*]}")
}

prepare() {
    local suite=${3:-full} mode=${4:-}
    select_suite "$suite"
    local base=${1:-} commit=${2:-} manifest
    baseline=none
    if [ -d "$base" ]; then
        short_results=("$base"/short/*.jsonl)
        if [ "${#short_results[@]}" -lt 2 ]; then
            echo "error: expected short and lead3s results in $base/short" >&2
            printf 'Remeasure the base commit with just accuracy-check "" COMMIT %q\n' "$suite" >&2
            exit 1
        fi
        baseline=cached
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
            baseline=measured
        else
            echo "warning: $commit predates the speech bench" >&2
        fi
    fi

    report=
    if [ "$#" -gt 3 ]; then
        if [ "$#" -ne 5 ] || { [ "$4" != --report ] && [ "$4" != --prepare ]; }; then
            echo "usage: accuracy.sh BASE COMMIT SUITE [--report DIR | --prepare DIR]" >&2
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
    if [ "$suite" = full ]; then
        "$bench" stt corpus build librispeech
    else
        "$bench" stt corpus build librispeech-small --out "$sample"
    fi
    "$bench" stt corpus build short --out "$short"
    "$bench" stt corpus build lead3s --from "$short" --out "$run/lead3s"
    "$bench" stt corpus build dictation --out "$run/dictation"
    "$bench" stt corpus build prose --out "$run/prose"

    if [ "$baseline" = cached ]; then
        echo "Base · reusing saved results from $base" >&2
        score_base "$base"
    fi
    if [ "$mode" != --prepare ]; then
        model=$("$bench" stt model fetch parakeet)
    fi
    if [ "$baseline" = measured ]; then build_base "$mode"; fi
}

case "${1:-}" in
    --measure)
        run=${2:?missing run folder}
        report=
        case "$3" in
            candidate) driver=HEAD ;;
            measured) driver="$run/driver/HEAD/aria-bench-driver" ;;
            *) echo "unknown accuracy role: $3" >&2; exit 1 ;;
        esac
        model=$("$bench" stt model fetch parakeet)
        measure "$3" "$4" "$driver"
        exit 0
        ;;
    --check)
        run=${2:?missing run folder}
        report=$run/verdicts.txt
        select_suite "$3"
        baseline=$(cat "$run/baseline")
        case "$baseline" in
            measured) score_base "$run/measured" ;;
            cached) test -d "$run/base" ;;
            none) ;;
            *) echo "unknown baseline: $baseline" >&2; exit 1 ;;
        esac
        ;;
    *)
        prepare "$@"
        if [ "${4:-}" = --prepare ]; then
            echo "$baseline" > "$run/baseline"
            exit 0
        fi
        if [ "$baseline" = measured ]; then score_base "$run/measured"; fi
        measure candidate all HEAD
        ;;
esac

spoken=("$run"/candidate/*.jsonl "$run"/candidate/short/*.jsonl)
written=("$run"/candidate/dictation/*.jsonl)
if [ "${#spoken[@]}" -ne "$((2 * ${#corpora[@]} + 2))" ] || [ "${#written[@]}" -ne 3 ]; then
    echo "error: missing accuracy results" >&2
    exit 1
fi
prose_results=("$run"/candidate/prose/*.jsonl)
if [ "${#prose_results[@]}" -ne 1 ] || [ ! -f "${prose_results[0]}" ]; then
    echo "error: expected one prose result" >&2
    exit 1
fi

status=0
if [ "$baseline" = none ]; then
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
if [ "$baseline" != none ]; then
    for result in "${spoken[@]}"; do
        check "$result" --baseline "$run/base/${result#"$run/candidate/"}" --max-wer-increase 0.005
    done
    for result in "${written[@]}"; do
        check "$result" --baseline "$run/base/dictation/${result##*/}" --check-written
    done
fi
exit "$status"
