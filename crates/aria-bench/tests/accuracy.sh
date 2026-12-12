#!/usr/bin/env bash
set -euo pipefail

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/crates/aria-bench/scripts"
cp justfile Cargo.toml "$fixture/"
cp crates/aria-bench/scripts/{accuracy,accuracy-inputs,build-driver}.sh "$fixture/crates/aria-bench/scripts/"
cd "$fixture"
mkdir -p crates/aria-bench/corpus
touch crates/aria-bench/corpus/librispeech-{pr.txt,short.tsv,test-clean.tsv}
export TMPDIR="$fixture"
export PATH="$fixture/bin:$PATH"
mkdir -p build/accuracy target/release bin
for name in librispeech librispeech-pr; do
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
target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target/release"
if [ -f base-checkout ]; then
    echo measured > "$target/release/aria-bench-driver"
else
    echo candidate > "$target/release/aria-bench-driver"
fi
STUB
cat > target/release/aria-bench <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case "$2" in
    corpus)
        echo "$4" >> built
        if [[ $4 == librispeech-pr ]]; then echo "$6" >> samples; fi
        ;;
    model) echo "$PWD/model" ;;
    run)
        shift 2
        while [ "$#" -gt 0 ]; do
            case "$1" in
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
        mkdir "$out"
        IFS=, read -ra folders <<< "$corpora"
        IFS=, read -ra stages <<< "$depths"
        for corpus in "${folders[@]}"; do
            for depth in "${stages[@]}"; do
                echo "$driver" > "$out/$depth-${corpus##*/}.jsonl"
            done
        done
        if [[ "$driver" == "${FAIL_DRIVER:-}" && "$depths" == model,pipeline ]]; then exit 1; fi
        ;;
    score)
        [[ $5 != *librispeech-pr* || -f samples ]] || exit 1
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
        [[ "${DECISION:-accepted}" == accepted ]]
        ;;
    *) exit 1 ;;
esac
STUB
chmod +x bin/* target/release/aria-bench
EXPECTED=original just accuracy-check build/Accuracy revision
[[ "$(cat built)" == $'librispeech\ndictation\nprose' ]]
EXPECTED=original just accuracy-check build/Accuracy revision pr
echo 'additional-id' >> crates/aria-bench/corpus/librispeech-pr.txt
EXPECTED=measured just accuracy-check "" revision pr
test "$(sort -u samples | wc -l)" -eq 2
[[ "$(cat build/accuracy/model-librispeech.jsonl)" == original ]]

for failed in candidate measured; do
    if EXPECTED=measured FAIL_DRIVER="$failed" just accuracy-check build/missing revision pr > failure.log 2>&1; then
        echo "accepted a failed $failed run" >&2
        exit 1
    fi
done

script=crates/aria-bench/scripts/accuracy.sh
bash "$script" "" "" pr --report "$fixture/sample"
[[ -f sample/candidate/model-librispeech-pr.jsonl && ! -d sample/base ]]
[[ ! -e sample/candidate/model-librispeech.jsonl ]]
grep -q 'Measured only' sample/verdicts.txt
grep -q 'exact written matches 1/1' sample/verdicts.txt
if EXPECTED=original DECISION=inconclusive bash "$script" build/Accuracy revision both --report "$fixture/main"; then
    echo "accepted an inconclusive comparison" >&2
    exit 1
fi
for result in build/accuracy/*.jsonl build/accuracy/dictation/*.jsonl; do
    grep -qFx "${result##*/} inconclusive" main/verdicts.txt
done
