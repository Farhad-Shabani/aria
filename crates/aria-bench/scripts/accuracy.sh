#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

root=$PWD
bench="$root/target/release/aria-bench"
full="$root/build/corpora/librispeech"
short="$root/build/corpora/short"
long="$root/build/corpora/long"
pause="$root/build/corpora/pause"

record_time() {
    local elapsed=$((SECONDS - $2))
    echo "$1 took ${elapsed}s" >&2
    if [ -n "${timings:-}" ]; then
        echo "| $1 | ${elapsed} s |" >> "$timings"
    fi
}

build_base() (
    local commit=$1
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
    mkdir "$run/driver"
    cp -R build/drivers/HEAD "$run/driver/"
)

select_groups() {
    local group lists
    sample=
    corpora=()
    phrases=()
    long_corpora=()
    include_written=false
    for group in "$@"; do
        case "$group" in
            librispeech) corpora+=("$full") ;;
            sample|short)
                if [ "$group" = sample ]; then
                    lists=$(bash crates/aria-bench/scripts/accuracy-inputs.sh --lists)
                    sample="$root/build/accuracy-corpora/$lists/librispeech-small"
                    corpora+=("$sample")
                fi
                phrases+=("$short")
                include_written=true
                ;;
            lead3s) phrases+=("$run/lead3s") ;;
            long) long_corpora+=("$long" "$pause") ;;
            *) echo "unknown accuracy group: $group" >&2; exit 1 ;;
        esac
    done
}

run_bench() {
    local allow_incomplete=$1 status=0
    shift
    "$bench" "$@" || status=$?
    # Exit 4 means all jobs completed with failed recordings.
    # Allow it for Base so Candidate still runs and `stt check` decides.
    if [ "$status" -eq 0 ] || { [ "$allow_incomplete" = true ] && [ "$status" -eq 4 ]; }; then
        return 0
    fi
    return "$status"
}

measure() {
    local role=$1 label driver allow_incomplete start=$SECONDS
    local out="${2:-$run}/$role"
    case "$role" in
        candidate) label=Candidate; driver=HEAD; allow_incomplete=false ;;
        measured) label=Base; driver="$run/driver/HEAD/aria-bench-driver"; allow_incomplete=true ;;
        *) echo "unknown accuracy role: $role" >&2; exit 1 ;;
    esac
    local -a args=(stt run --driver "$driver" --backend parakeet --model "$model" --device cpu --progress-label "$label")
    local IFS=,
    if [ "${#corpora[@]}" -gt 0 ]; then
        run_bench "$allow_incomplete" "${args[@]}" --depth model,pipeline --corpus "${corpora[*]}" --out "$out"
    fi
    if [ "${#phrases[@]}" -gt 0 ]; then
        run_bench "$allow_incomplete" "${args[@]}" --depth pipeline --corpus "${phrases[*]}" --out "$out/short"
    fi
    if [ "${#long_corpora[@]}" -gt 0 ]; then
        run_bench "$allow_incomplete" "${args[@]}" --depth pipeline --corpus "${long_corpora[*]}" --out "$out/long"
    fi
    if [ "$include_written" = true ]; then
        run_bench "$allow_incomplete" "${args[@]}" --depth pipeline,vocabulary,cleaned --delivery streaming,complete --corpus "$run/dictation" --out "$out/dictation"
        if [ "$role" = candidate ]; then
            run_bench false "${args[@]}" --depth pipeline --application com.apple.Notes --corpus "$run/prose" --out "$out/prose"
        fi
    fi
    record_time "$label benchmark" "$start"
}

score_base() {
    local IFS=,
    if [ "${#corpora[@]}" -gt 0 ]; then
        run_bench true stt score "$1" --corpus "${corpora[*]}" --out "$run/base"
    else
        mkdir -p "$run/base"
    fi
    if [ "${#phrases[@]}" -gt 0 ]; then
        run_bench true stt score "$1/short" --corpus "${phrases[*]}" --out "$run/base/short"
    fi
    if [ "${#long_corpora[@]}" -gt 0 ]; then
        run_bench true stt score "$1/long" --corpus "${long_corpora[*]}" --out "$run/base/long"
    fi
    if [ "$include_written" = true ]; then
        run_bench true stt score "$1/dictation" --corpus "$run/dictation" --out "$run/base/dictation"
    fi
}

all_groups_restored() {
    local group
    for group in "${groups[@]}"; do
        [ -d "build/restored-results/$group" ] || return 1
    done
}

prepare() {
    local base=${1:-} commit=${2:-} suite=${3:-full} manifest short_results long_results dictation_results
    case "$suite" in
        full) groups=(librispeech short lead3s) ;;
        small) groups=(sample lead3s) ;;
        both) groups=(librispeech sample lead3s long) ;;
        long) groups=(long) ;;
        *) echo "unknown accuracy suite: $suite" >&2; exit 1 ;;
    esac
    baseline=none
    if [ "${4:-}" = --prepare ]; then
        if [ -n "$base" ]; then
            echo "error: --prepare takes an empty BASE. Hand it saved results with --restore." >&2
            exit 1
        fi
        if all_groups_restored; then baseline=restored; fi
    elif [ -d "$base" ]; then
        if [[ " ${groups[*]} " == *" lead3s "* ]]; then
            short_results=("$base"/short/*.jsonl)
            if [ "${#short_results[@]}" -lt 2 ]; then
                echo "error: expected short and lead3s results in $base/short" >&2
                printf 'Remeasure the base commit with just accuracy-check "" COMMIT %q\n' "$suite" >&2
                exit 1
            fi
        fi
        if [[ " ${groups[*]} " == *" long "* ]]; then
            long_results=("$base"/long/*.jsonl)
            if [ "${#long_results[@]}" -lt 2 ]; then
                echo "error: expected long and pause results in $base/long" >&2
                printf 'Remeasure the base commit with just accuracy-check "" COMMIT %q\n' "$suite" >&2
                exit 1
            fi
        fi
        if [[ " ${groups[*]} " == *" sample "* ]] || [[ " ${groups[*]} " == *" short "* ]]; then
            dictation_results=("$base"/dictation/*.jsonl)
            if [ "${#dictation_results[@]}" -lt 6 ]; then
                echo "error: expected streaming and complete dictation results in $base/dictation" >&2
                printf 'Remeasure the base commit with just accuracy-check "" COMMIT %q\n' "$suite" >&2
                exit 1
            fi
        fi
        baseline=cached
    fi
    if [ "$baseline" = none ] && { [ -n "$base" ] || [ -n "$commit" ]; }; then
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
            echo 'usage: accuracy.sh BASE COMMIT SUITE [--report DIR] | "" COMMIT SUITE --prepare DIR' >&2
            exit 1
        fi
        run=${5:?missing report folder}
        mkdir -m 700 -- "$run"
        run=$(cd "$run" && pwd)
        report="$run/verdicts.txt"
        timings="$run/timings.md"
    else
        mkdir -p build
        run="$(mktemp -d "$root/build/accuracy.XXXXXXXX")"
    fi
    echo "Accuracy results in $run" >&2
    select_groups "${groups[@]}"
    if [ -n "$sample" ]; then
        "$bench" stt corpus build librispeech-small --out "$sample"
    elif [ "${#corpora[@]}" -gt 0 ]; then
        "$bench" stt corpus build librispeech
    fi
    if [ "${#phrases[@]}" -gt 0 ]; then
        "$bench" stt corpus build short --out "$short"
        "$bench" stt corpus build lead3s --from "$short" --out "$run/lead3s"
    fi
    if [ "${#long_corpora[@]}" -gt 0 ]; then
        "$bench" stt corpus build long --out "$long"
        "$bench" stt corpus build pause --out "$pause"
    fi
    if [ "$include_written" = true ]; then
        "$bench" stt corpus build dictation --out "$run/dictation"
        "$bench" stt corpus build prose --out "$run/prose"
    fi

    if [ "$baseline" = cached ]; then
        echo "Base · reusing saved results from $base" >&2
        score_base "$base"
    fi
    if [ "$baseline" = measured ]; then build_base "$commit"; fi
}

case "${1:-}" in
    --restore)
        group=${2:?missing group}
        cache="build/stored-results/$group"
        image=$(bash crates/aria-bench/scripts/accuracy-inputs.sh --image)
        if [ "$3" = true ] && [ -d "$cache/$image" ]; then
            mkdir -p build/restored-results
            mv "$cache/$image" "build/restored-results/$group"
        else
            # A failed extraction can leave files where the next baseline must be staged.
            rm -rf "$cache"
        fi
        exit 0
        ;;
    --measure)
        run=${2:?missing run folder}
        group=${3:?missing group}
        select_groups "$group"
        pair="$run/pairs/$group"
        mkdir -p "$pair"
        cache="build/restored-results/$group"
        bash crates/aria-bench/scripts/accuracy-inputs.sh --image > "$pair/image"
        timings="$pair/timings.md"
        model=$("$bench" stt model fetch parakeet)
        baseline=$(cat "$run/baseline")
        if [ "$baseline" != none ]; then
            if [ -d "$cache" ]; then
                mv "$cache" "$pair/measured"
                echo '| Base benchmark | cached |' >> "$timings"
            else
                measure measured "$pair"
            fi
        fi
        measure candidate "$pair"
        exit 0
        ;;
    --check)
        run=${2:?missing run folder}
        report=$run/verdicts.txt
        read -ra groups < "$run/groups"
        select_groups "${groups[@]}"
        baseline=$(cat "$run/baseline")
        for group in "${groups[@]}"; do
            pair="$run/pairs/$group"
            cp -R "$pair/candidate" "$run/"
            if [ "$baseline" != none ]; then cp -R "$pair/measured" "$run/"; fi
            sed "s/^| /| $group: /" "$pair/timings.md" >> "$run/timings.md"
        done
        if [ "$baseline" != none ]; then score_base "$run/measured"; fi
        ;;
    --stage)
        run=${2:?missing run folder}
        role=${3:?missing role}
        if [ ! -d "$run/$role" ]; then exit 0; fi
        read -ra groups < "$run/groups"
        for group in "${groups[@]}"; do
            pair="$run/pairs/$group"
            image=$(cat "$pair/image")
            mkdir -p "build/stored-results/$group"
            mv "$pair/$role" "build/stored-results/$group/$image"
            echo "$group=$image"
        done
        exit 0
        ;;
    *)
        prepare "$@"
        if [ "${4:-}" = --prepare ]; then
            echo "${groups[*]}" > "$run/groups"
            echo "$baseline" > "$run/baseline"
            exit 0
        fi
        model=$("$bench" stt model fetch parakeet)
        if [ "$baseline" = measured ]; then
            measure measured
            score_base "$run/measured"
        fi
        measure candidate
        ;;
esac

spoken=("$run"/candidate/*.jsonl "$run"/candidate/short/*.jsonl "$run"/candidate/long/*.jsonl)
written=("$run"/candidate/dictation/*.jsonl)
expected_written=0
if [ "$include_written" = true ]; then expected_written=6; fi
if [ "${#spoken[@]}" -ne "$((2 * ${#corpora[@]} + ${#phrases[@]} + ${#long_corpora[@]}))" ] || [ "${#written[@]}" -ne "$expected_written" ]; then
    echo "error: missing accuracy results" >&2
    exit 1
fi
prose_results=()
if [ "$include_written" = true ]; then
    prose_results=("$run"/candidate/prose/*.jsonl)
    if [ "${#prose_results[@]}" -ne 1 ] || [ ! -f "${prose_results[0]}" ]; then
        echo "error: expected one prose result" >&2
        exit 1
    fi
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
if [ "${#prose_results[@]}" -eq 1 ]; then
    check "${prose_results[0]}" --exact-written
fi
if [ "$baseline" != none ]; then
    if [ "${#spoken[@]}" -gt 0 ]; then
        for result in "${spoken[@]}"; do
            check "$result" --baseline "$run/base/${result#"$run/candidate/"}" --max-wer-increase 0.005
        done
    fi
    if [ "${#written[@]}" -gt 0 ]; then
        for result in "${written[@]}"; do
            check "$result" --baseline "$run/base/dictation/${result##*/}" --check-written
        done
    fi
fi
exit "$status"
