#!/usr/bin/env bash
set -euo pipefail

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/crates/aria-bench/scripts"
cp justfile Cargo.toml "$fixture/"
cp crates/aria-bench/scripts/{accuracy,accuracy-inputs,build-driver}.sh "$fixture/crates/aria-bench/scripts/"
cd "$fixture"
mkdir -p crates/aria-bench/corpus
touch crates/aria-bench/corpus/librispeech-{small.txt,short.tsv,test-clean.tsv}
export TMPDIR="$fixture"
export PATH="$fixture/bin:$PATH"
mkdir -p build/accuracy target/release bin
for name in librispeech librispeech-small; do
    for depth in model pipeline; do
        echo original > "build/accuracy/$depth-$name.jsonl"
    done
done
mkdir build/accuracy/dictation
for depth in pipeline vocabulary cleaned; do
    echo original > "build/accuracy/dictation/$depth-dictation.jsonl"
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
if [[ $1 == clean ]]; then
    [[ "$*" == *--workspace* && "$*" == *--release* ]] || exit 1
    while [[ $1 != --target-dir ]]; do shift; done
    [[ -f "$2/../base-checkout" && -f "$2/release/aria-bench-driver" ]] || exit 1
    echo cleaned > "$2/release/aria-bench-driver"
    exit
fi
[[ " $* " == *" -p aria-bench "* && " $* " == *" -p aria-bench-driver "* ]] || exit 1
target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target/release"
if [ -f base-checkout ]; then
    if [ -f "$TMPDIR/target/CACHEDIR.TAG" ]; then
        [[ -f "$target/release/dependency" && $(cat "$target/release/aria-bench-driver") == cleaned ]] || exit 1
    else
        test ! -e "$target/release/aria-bench-driver"
    fi
    echo measured > "$target/release/aria-bench-driver"
else
    touch "$target/CACHEDIR.TAG" "$target/release/dependency"
    echo candidate > "$target/release/aria-bench-driver"
fi
STUB
cat > target/release/aria-bench <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case "$2" in
    corpus)
        echo "$4" >> built
        if [[ $4 == librispeech-small ]]; then echo "$6" >> samples; fi
        ;;
    model) echo "$PWD/model" ;;
    run)
        shift 2
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --progress-label) label=$2 ;;
                --depth) depths=$2 ;;
                --application) application=$2 ;;
                --corpus) corpora=$2 ;;
                --out) out=$2 ;;
            esac
            shift 2
        done
        if [[ $corpora == */prose ]]; then
            [[ $application == com.apple.Notes && $depths == pipeline ]] || exit 1
        fi
        driver=$(cat build/drivers/HEAD/aria-bench-driver)
        echo "$driver $label" >> "$TMPDIR/order"
        mkdir "$out"
        IFS=, read -ra folders <<< "$corpora"
        IFS=, read -ra depth_list <<< "$depths"
        for corpus in "${folders[@]}"; do
            for depth in "${depth_list[@]}"; do
                echo "$driver" > "$out/$depth-${corpus##*/}.jsonl"
            done
        done
        if [[ "$driver" == "${FAIL_DRIVER:-}" && "$depths" == model,pipeline ]]; then exit 1; fi
        ;;
    score)
        [[ $5 != *librispeech-small* || -f samples ]] || exit 1
        mkdir "$7"
        cp "$3"/*.jsonl "$7/"
        ;;
    check)
        [[ "$(cat "$3")" == candidate ]] || exit 1
        if [[ "$3" == */prose/* ]]; then
            [[ "$4" == --exact-written ]] || exit 1
            echo "exact written matches 1/1"
            exit 0
        fi
        [[ "$(cat "$5")" == "$EXPECTED" ]] || exit 1
        case "$3" in
            */dictation/*) [[ "$6" == --check-written ]] || exit 1 ;;
            *) [[ "$6" == --max-wer-increase && "$7" == 0.005 ]] || exit 1 ;;
        esac
        echo "${DECISION:-accepted}"
        [[ "${DECISION:-accepted}" == accepted ]] || exit 1
        ;;
    *) exit 1 ;;
esac
STUB
chmod +x bin/* target/release/aria-bench
EXPECTED=original just accuracy-check build/Accuracy revision
[[ "$(cat built)" == $'librispeech\ndictation\nprose' ]] || exit 1
EXPECTED=original just accuracy-check build/Accuracy revision small
echo 'additional-id' >> crates/aria-bench/corpus/librispeech-small.txt
: > order
EXPECTED=measured just accuracy-check "" revision small
[[ $(cat order) == $'measured Base\nmeasured Base\ncandidate Candidate\ncandidate Candidate\ncandidate Candidate' ]] || exit 1
[[ $(cat target/release/aria-bench-driver) == candidate ]] || exit 1
test "$(sort -u samples | wc -l)" -eq 2
[[ "$(cat build/accuracy/model-librispeech.jsonl)" == original ]] || exit 1

for failed in candidate measured; do
    if EXPECTED=measured FAIL_DRIVER="$failed" just accuracy-check build/missing revision small > failure.log 2>&1; then
        echo "accepted a failed $failed run" >&2
        exit 1
    fi
done

script=crates/aria-bench/scripts/accuracy.sh
mv target/CACHEDIR.TAG target/unmarked
EXPECTED=measured bash "$script" "" revision small
bash "$script" "" "" small --report "$fixture/sample"
[[ -f sample/candidate/model-librispeech-small.jsonl && ! -d sample/base ]] || exit 1
[[ ! -e sample/candidate/model-librispeech.jsonl ]] || exit 1
grep -q 'Measured only' sample/verdicts.txt
grep -q 'exact written matches 1/1' sample/verdicts.txt
if EXPECTED=original DECISION=inconclusive bash "$script" build/Accuracy revision both --report "$fixture/main"; then
    echo "accepted an inconclusive comparison" >&2
    exit 1
fi
for result in build/accuracy/*.jsonl build/accuracy/dictation/*.jsonl; do
    grep -qFx "${result##*/} inconclusive" main/verdicts.txt
done
