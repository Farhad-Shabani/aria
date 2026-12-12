#!/usr/bin/env bash
set -euo pipefail

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/crates/aria-bench/"{scripts,corpus}
cp justfile Cargo.toml "$fixture/"
cp crates/aria-bench/scripts/{accuracy,build-driver}.sh "$fixture/crates/aria-bench/scripts/"
cp crates/aria-bench/corpus/librispeech-{pr.txt,test-clean.tsv} "$fixture/crates/aria-bench/corpus/"
cd "$fixture"
export TMPDIR="$fixture"
export PATH="$fixture/bin:$PATH"
export GITHUB_OUTPUT="$fixture/output"
export GITHUB_STEP_SUMMARY="$fixture/summary"
mkdir -p build/accuracy target/release bin
for name in librispeech librispeech-pr; do
    for depth in model pipeline; do
        echo original > "build/accuracy/$depth-$name.jsonl"
    done
done
if [ ! -d build/Accuracy ]; then
    ln -s accuracy build/Accuracy
fi

cat > bin/git <<'STUB'
#!/usr/bin/env bash
case "$1" in
    status|cat-file|-C) ;;
    rev-parse) echo revision ;;
    ls-tree) echo crates/aria-bench-driver/Cargo.toml ;;
    worktree) touch "$5/base-checkout" ;;
    *) exit 1 ;;
esac
STUB
cat > bin/cargo <<'STUB'
#!/usr/bin/env bash
set -eu
target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target/release"
touch "$target/release/aria-bench-driver"
echo build >> "$TMPDIR/builds"
STUB
cat > target/release/aria-bench <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case "$2" in
    corpus)
        mkdir -p build/corpora/librispeech
        awk '{print "/audio/" $1 ".wav\twords"}' crates/aria-bench/corpus/librispeech-test-clean.tsv > build/corpora/librispeech/manifest.tsv
        echo corpus >> preparations
        ;;
    model) echo model >> preparations; echo "$PWD/model" ;;
    run)
        shift 2
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --corpus) corpora=$2 ;;
                --out) out=$2 ;;
                --depth) [[ "$2" == model,pipeline ]] || exit 1 ;;
            esac
            shift 2
        done
        [[ -f build/drivers/HEAD/aria-bench-driver ]] || exit 1
        case "$SUITE" in
            full) [[ "$corpora" == */librispeech ]] || exit 1 ;;
            both) [[ "$corpora" == */librispeech,*/librispeech-pr ]] || exit 1 ;;
            pr) [[ "$corpora" != *,* && "$corpora" == */librispeech-pr ]] || exit 1 ;;
        esac
        if [ "$SUITE" != full ]; then
            sample=${corpora##*,}/manifest.tsv
            [[ "$(wc -l < "$sample")" -eq 14 ]] || exit 1
            [[ "$(cut -d- -f1 "$sample" | sort -u | wc -l)" -eq 14 ]] || exit 1
        fi
        mkdir "$out"
        driver=candidate
        if [ -f base-checkout ]; then driver=measured; fi
        IFS=, read -ra folders <<< "$corpora"
        for corpus in "${folders[@]}"; do
            for depth in model pipeline; do
                echo "$driver" > "$out/$depth-${corpus##*/}.jsonl"
            done
        done
        if [ "$driver" = "${FAIL_DRIVER:-}" ]; then exit 1; fi
        ;;
    score) cp -R "$3/." "$7" ;;
    check)
        [[ "$(cat "$3")" == candidate ]] || exit 1
        [[ "$(cat "$5")" == "$EXPECTED" ]] || exit 1
        [[ "$6 $7" == "--max-wer-increase 0.005" ]] || exit 1
        [[ "$8" == --summary ]] || exit 1
        echo checked >> checks
        echo "${DECISION:-accepted}"
        [[ "${DECISION:-accepted}" == accepted ]]
        ;;
    *) exit 1 ;;
esac
STUB
chmod +x bin/* target/release/aria-bench
SUITE=full EXPECTED=original just accuracy-check build/Accuracy revision
SUITE=pr EXPECTED=measured just accuracy-check "" revision pr
SUITE=both EXPECTED=original just accuracy-check build/Accuracy revision both
[[ "$(wc -l < builds)" -eq 4 ]] || exit 1
[[ "$(wc -l < preparations)" -eq 6 ]] || exit 1
[[ "$(wc -l < checks)" -eq 8 ]] || exit 1
[[ "$(cat build/accuracy/model-librispeech.jsonl)" == original ]] || exit 1
[[ "$(sort -u output | wc -l)" -eq 3 ]] || exit 1
while IFS='=' read -r key run; do
    [[ "$key" == directory && -d "$run/candidate" && -d "$run/base" ]] || exit 1
done < output

for failed in candidate measured; do
    if SUITE=pr EXPECTED=measured FAIL_DRIVER="$failed" just accuracy-check build/missing revision pr > failure.log 2>&1; then
        echo "accepted a failed $failed run" >&2
        exit 1
    fi
done
[[ "$(wc -l < checks)" -eq 8 ]] || exit 1

grep -q 'accepted' summary
SUITE=pr just accuracy-check "" "" pr
grep -q 'Measured only' summary
if SUITE=pr EXPECTED=original DECISION=inconclusive just accuracy-check build/Accuracy revision pr; then
    echo "accepted an inconclusive comparison" >&2
    exit 1
fi
[[ "$(grep -c inconclusive summary)" -eq 2 ]]
