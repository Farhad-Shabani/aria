#!/usr/bin/env bash
set -euo pipefail

fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/crates/aria-bench/scripts"
cp justfile Cargo.toml "$fixture/"
cp crates/aria-bench/scripts/{accuracy,accuracy-inputs,build-driver}.sh "$fixture/crates/aria-bench/scripts/"
cd "$fixture"
mkdir -p crates/aria-bench/corpus
touch crates/aria-bench/corpus/librispeech-{small.txt,short.tsv,test-clean.tsv,long.tsv,pause.tsv}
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
    for delivery in streaming complete; do
        echo original > "build/accuracy/dictation/$depth-dictation-$delivery.jsonl"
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
    # The base revision may not declare the latency feature.
    [[ " $* " != *" --features "* ]] || exit 1
    if [ -n "${FAIL_BASE_BUILD:-}" ]; then
        echo "error: could not compile the base" >&2
        exit 101
    fi
    if [ -f "$TMPDIR/target/CACHEDIR.TAG" ]; then
        [[ -f "$target/release/dependency" && $(cat "$target/release/aria-bench-driver") == cleaned ]] || exit 1
    else
        test ! -e "$target/release/aria-bench-driver"
    fi
    echo measured > "$target/release/aria-bench-driver"
else
    [[ " $* " == *" --features aria-bench-driver/latency-bench "* ]] || exit 1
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
        if [[ $4 == lead3s ]]; then
            [[ $5 == --from && $6 == "$TMPDIR/build/corpora/short" && $7 == --out ]] || exit 1
            echo "$6,$8" > phrases
        fi
        if [[ $4 == librispeech-small ]]; then echo "$6" >> samples; fi
        ;;
    model) echo "$PWD/model" ;;
    run)
        shift 2
        deliveries=streaming
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --driver) driver=$2 ;;
                --progress-label) label=$2 ;;
                --depth) depths=$2 ;;
                --delivery) deliveries=$2 ;;
                --application) application=$2 ;;
                --corpus) corpora=$2 ;;
                --out) out=$2 ;;
            esac
            shift 2
        done
        if [[ $out == */short ]]; then
            phrases=$(cat "$TMPDIR/phrases")
            [[ $depths == pipeline ]] || exit 1
            [[ $corpora == "$phrases" || $corpora == "${phrases%,*}" || $corpora == "${phrases#*,}" ]] || exit 1
        fi
        if [[ $out == */long ]]; then
            [[ $depths == pipeline ]] || exit 1
            [[ $corpora == "$TMPDIR/build/corpora/long,$TMPDIR/build/corpora/pause" ]] || exit 1
        fi
        if [[ $out == */dictation ]]; then
            [[ $depths == pipeline,vocabulary,cleaned && $deliveries == streaming,complete ]] || exit 1
        fi
        if [[ $corpora == */prose ]]; then
            [[ $application == com.apple.Notes && $depths == pipeline ]] || exit 1
        fi
        case "$driver" in
            HEAD)
                [[ "$label" == Candidate ]] || exit 1
                driver=$(cat build/drivers/HEAD/aria-bench-driver)
                ;;
            /*/driver/HEAD/aria-bench-driver)
                [[ "$label" == Base ]] || exit 1
                driver=$(cat "$driver")
                ;;
            *) exit 1 ;;
        esac
        echo "$driver $label ${out##*/}" >> "$TMPDIR/order"
        mkdir -p "${out%/*}"
        mkdir "$out"
        IFS=, read -ra folders <<< "$corpora"
        IFS=, read -ra depth_list <<< "$depths"
        IFS=, read -ra delivery_list <<< "$deliveries"
        for corpus in "${folders[@]}"; do
            for depth in "${depth_list[@]}"; do
                if [[ $out == */dictation ]]; then
                    for delivery in "${delivery_list[@]}"; do
                        echo "$driver" > "$out/$depth-${corpus##*/}-$delivery.jsonl"
                    done
                else
                    echo "$driver" > "$out/$depth-${corpus##*/}.jsonl"
                fi
            done
        done
        if [[ "$driver" == "${FAIL_DRIVER:-}" && "$depths" == model,pipeline ]]; then exit 1; fi
        if [[ "$driver" == "${INCOMPLETE_DRIVER:-}" ]]; then exit 4; fi
        ;;
    score)
        [[ ! -d ${7%/base*}/candidate || $3 == */measured || $3 == */measured/* ]] || exit 1
        [[ $5 != *librispeech-small* || -f samples ]] || exit 1
        if [[ $3 == */short ]]; then [[ $5 == "$(cat phrases)" ]] || exit 1; fi
        mkdir "$7"
        cp "$3"/*.jsonl "$7/"
        if [ -n "${INCOMPLETE_SCORE:-}" ]; then exit 4; fi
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
        if [[ ${3##*/} == "${REGRESSION:-}" ]]; then
            echo regressed
            exit 1
        fi
        echo "${DECISION:-accepted}"
        [[ "${DECISION:-accepted}" == accepted ]] || exit 1
        ;;
    *) exit 1 ;;
esac
STUB
chmod +x bin/* target/release/aria-bench
if just accuracy-check build/Accuracy "" small > failure.log 2>&1; then
    echo "accepted a saved run without short results" >&2
    exit 1
fi
[[ ! -e built ]] || exit 1
grep -qF 'just accuracy-check "" COMMIT small' failure.log

mkdir build/accuracy/short
for name in short lead3s; do
    echo original > "build/accuracy/short/pipeline-$name.jsonl"
done
EXPECTED=original just accuracy-check build/Accuracy revision
[[ "$(cat built)" == $'librispeech\nshort\nlead3s\ndictation\nprose' ]] || exit 1
EXPECTED=original just accuracy-check build/Accuracy revision small
echo 'additional-id' >> crates/aria-bench/corpus/librispeech-small.txt
: > order
EXPECTED=measured just accuracy-check "" revision small
diff -u order - <<'ORDER'
measured Base measured
measured Base short
measured Base dictation
candidate Candidate candidate
candidate Candidate short
candidate Candidate dictation
candidate Candidate prose
ORDER
[[ $(cat target/release/aria-bench-driver) == candidate ]] || exit 1
test "$(sort -u samples | wc -l)" -eq 2
[[ "$(cat build/accuracy/model-librispeech.jsonl)" == original ]] || exit 1

for failed in candidate measured; do
    if EXPECTED=measured FAIL_DRIVER="$failed" just accuracy-check build/missing revision small > failure.log 2>&1; then
        echo "accepted a failed $failed run" >&2
        exit 1
    fi
done

if FAIL_BASE_BUILD=1 EXPECTED=measured just accuracy-check "" revision small > failure.log 2>&1; then
    echo "accepted a base that failed to build" >&2
    exit 1
fi
grep -qF 'could not compile the base' failure.log

script=crates/aria-bench/scripts/accuracy.sh
mv target/CACHEDIR.TAG target/unmarked
EXPECTED=measured bash "$script" "" revision small
bash "$script" "" "" small --report "$fixture/sample"
[[ -f sample/candidate/model-librispeech-small.jsonl && ! -d sample/base ]] || exit 1
[[ ! -e sample/candidate/model-librispeech.jsonl ]] || exit 1
for name in short lead3s; do
    [[ -f sample/candidate/short/pipeline-$name.jsonl ]] || exit 1
done
grep -q 'Measured only' sample/verdicts.txt
grep -q 'exact written matches 1/1' sample/verdicts.txt
if EXPECTED=original DECISION=inconclusive bash "$script" build/Accuracy revision both --report "$fixture/missing-long" > failure.log 2>&1; then
    echo "accepted a saved both run without long results" >&2
    exit 1
fi
grep -qF 'expected long and pause results' failure.log

mkdir build/accuracy/long
for name in long pause; do
    echo original > "build/accuracy/long/pipeline-$name.jsonl"
done
if EXPECTED=original DECISION=inconclusive bash "$script" build/Accuracy revision both --report "$fixture/main"; then
    echo "accepted an inconclusive comparison" >&2
    exit 1
fi
for result in build/accuracy/*.jsonl build/accuracy/short/*.jsonl build/accuracy/long/*.jsonl build/accuracy/dictation/*.jsonl; do
    grep -qFx "${result##*/} inconclusive" main/verdicts.txt
done

measure_groups() {
    local run=$1 group version
    local -a groups
    read -ra groups < "$run/groups"
    mv "$run" "$run-prepared"
    for group in "${groups[@]}"; do
        cp -R "$run-prepared" "$run"
        version=${2:-$group}
        ImageVersion="$version" bash "$script" --measure "$run" "$group"
        mv "$run" "$run-$group"
    done
    mv "$run-prepared" "$run"
    for group in "${groups[@]}"; do
        cp -R "$run-$group/pairs" "$run/"
        test "$(cat "$run/pairs/$group/image")" = "ubuntu26-${2:-$group}"
    done
}

export ImageOS=ubuntu26 ImageVersion=prepare
EXPECTED=measured bash "$script" "" revision both --report "$fixture/serial"
bash "$script" "" revision both --prepare "$fixture/split"
[[ $(cat split/groups) == "librispeech sample lead3s long" ]] || exit 1
measure_groups "$fixture/split"
EXPECTED=measured bash "$script" --check "$fixture/split"
diff -r serial/candidate split/candidate
diff -r serial/measured split/measured
diff -u serial/verdicts.txt split/verdicts.txt

stage() {
    local run=$1 group image="ubuntu26-$ImageVersion"
    bash "$script" --stage "$fixture/$run" measured > staged
    for group in sample lead3s; do
        grep -qFx "$group=$image" staged
        diff -r "$run-$group/pairs/$group/measured" "build/stored-results/$group/$image"
    done
}

export ImageVersion=20261129.15.1
bash "$script" "" revision small --prepare "$fixture/old"
measure_groups "$fixture/old" "$ImageVersion"
EXPECTED=measured bash "$script" --check "$fixture/old"
stage old
bash "$script" --restore sample true
bash "$script" --restore lead3s false
bash "$script" "" revision small --prepare "$fixture/mixed"
: > order
measure_groups "$fixture/mixed" "$ImageVersion"
diff -u <(grep ' Base ' order) - <<'ORDER'
measured Base short
ORDER
EXPECTED=measured bash "$script" --check "$fixture/mixed"

stage mixed
bash "$script" --restore sample true
bash "$script" --restore lead3s true
bash "$script" "" revision small --prepare "$fixture/cached"
test ! -d cached/driver
measure_groups "$fixture/cached" "$ImageVersion"
if EXPECTED=measured bash "$script" --check "$fixture/cached-sample"; then
    echo "accepted a run without the lead3s group" >&2
    exit 1
fi
EXPECTED=measured bash "$script" --check "$fixture/cached"
diff -r sample/candidate cached/candidate

stage cached
export ImageVersion=20261214.36.1
bash "$script" --restore sample true
mkdir -p "build/stored-results/lead3s/ubuntu26-$ImageVersion"
bash "$script" --restore lead3s ""
bash "$script" "" revision small --prepare "$fixture/updated"
: > order
measure_groups "$fixture/updated" "$ImageVersion"
diff -u <(grep ' Base ' order) - <<'ORDER'
measured Base measured
measured Base short
measured Base dictation
measured Base short
ORDER
EXPECTED=measured bash "$script" --check "$fixture/updated"
diff -u cached/verdicts.txt updated/verdicts.txt
stage updated

bash "$script" "" "" small --prepare "$fixture/early"
measure_groups "$fixture/early"
bash "$script" --check "$fixture/early"
diff -u sample/verdicts.txt early/verdicts.txt
bash "$script" --stage "$fixture/early" measured > staged
test ! -s staged
if bash "$script" build/Accuracy revision small --prepare "$fixture/saved" 2> errors; then
    echo "prepared a run from a saved folder" >&2
    exit 1
fi
grep -q 'empty BASE' errors

EXPECTED=original bash "$script" build/Accuracy revision small --report "$fixture/pr"
diff -r cached/candidate pr/candidate
diff -u cached/verdicts.txt pr/verdicts.txt
if EXPECTED=measured REGRESSION=pipeline-lead3s.jsonl bash "$script" "" revision small --report "$fixture/regressed"; then
    echo "accepted a regression confined to the noisy lead-in" >&2
    exit 1
fi
grep -qFx 'pipeline-lead3s.jsonl regressed' regressed/verdicts.txt
grep -qFx 'pipeline-short.jsonl accepted' regressed/verdicts.txt
EXPECTED=measured bash "$script" "" revision long --report "$fixture/long-only"
[[ -f long-only/candidate/long/pipeline-long.jsonl && -f long-only/candidate/long/pipeline-pause.jsonl ]] || exit 1
[[ ! -d long-only/candidate/dictation && ! -d long-only/candidate/prose ]] || exit 1
INCOMPLETE_DRIVER=measured INCOMPLETE_SCORE=1 EXPECTED=measured bash "$script" "" revision long --report "$fixture/base-incomplete"
[[ -f base-incomplete/candidate/long/pipeline-long.jsonl ]] || exit 1
status=0
INCOMPLETE_DRIVER=candidate EXPECTED=measured bash "$script" "" revision long --report "$fixture/candidate-incomplete" > failure.log 2>&1 || status=$?
if [ "$status" -ne 4 ]; then
    echo "expected exit 4 for an incomplete candidate run, got $status" >&2
    exit 1
fi

mkdir -p build/streaming-only/dictation
cp build/accuracy/model-librispeech-small.jsonl build/accuracy/pipeline-librispeech-small.jsonl build/streaming-only/
cp -R build/accuracy/short build/streaming-only/
cp build/accuracy/dictation/*-streaming.jsonl build/streaming-only/dictation/
if EXPECTED=original bash "$script" build/streaming-only revision small --report "$fixture/streaming-only" 2> errors; then
    echo "accepted a saved baseline without complete dictation results" >&2
    exit 1
fi
grep -q 'expected streaming and complete dictation results' errors
