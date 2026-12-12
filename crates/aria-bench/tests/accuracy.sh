#!/usr/bin/env bash
set -euo pipefail

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/crates/aria-bench/scripts"
cp justfile Cargo.toml "$fixture/"
cp crates/aria-bench/scripts/{accuracy,build-driver}.sh "$fixture/crates/aria-bench/scripts/"
cd "$fixture"
export TMPDIR="$fixture"
export PATH="$fixture/bin:$PATH"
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
    corpus) ;;
    model) echo "$PWD/model" ;;
    run)
        shift 2
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --corpus) corpora=$2 ;;
                --out) out=$2 ;;
            esac
            shift 2
        done
        driver=$(cat build/drivers/HEAD/aria-bench-driver)
        mkdir "$out"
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
        echo "${DECISION:-accepted}"
        [[ "${DECISION:-accepted}" == accepted ]]
        ;;
    *) exit 1 ;;
esac
STUB
chmod +x bin/* target/release/aria-bench
EXPECTED=original just accuracy-check build/Accuracy revision
EXPECTED=measured just accuracy-check "" revision pr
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
if EXPECTED=original DECISION=inconclusive bash "$script" build/Accuracy revision both --report "$fixture/main"; then
    echo "accepted an inconclusive comparison" >&2
    exit 1
fi
for result in build/accuracy/*.jsonl; do
    grep -qFx "${result##*/} inconclusive" main/verdicts.txt
done
