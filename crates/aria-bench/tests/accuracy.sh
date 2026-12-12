#!/usr/bin/env bash
set -euo pipefail

runner="$(command -v just)"
fixture="$(mktemp -d)"
trap 'rm -rf "$fixture"' EXIT
cp justfile Cargo.toml "$fixture/"
cd "$fixture"
mkdir -p build/accuracy target/release bin
echo original > build/accuracy/job.jsonl
if [ ! -d build/Accuracy ]; then
    ln -s accuracy build/Accuracy
fi

cat > bin/just <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case "$1" in
    _accuracy-run)
        mkdir "$2"
        echo "${3:-candidate}" > "$2/job.jsonl"
        ;;
    _fetch-commit) [[ "$2" == revision ]] ;;
    _base-driver) echo measured ;;
    *) exit 1 ;;
esac
STUB
cat > bin/git <<'STUB'
#!/usr/bin/env bash
[[ "$*" == 'cat-file -e revision:crates/aria-bench-driver/Cargo.toml' ]]
STUB
cat > target/release/aria-bench <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case "$2" in
    score) cp -R "$3/." "$5" ;;
    check)
        [[ "$(cat "$3")" == candidate ]]
        [[ "$(cat "$5")" == "$EXPECTED" ]]
        echo checked >> checks
        ;;
    *) exit 1 ;;
esac
STUB
chmod +x bin/* target/release/aria-bench
export PATH="$PWD/bin:$PATH"
export GITHUB_OUTPUT="$PWD/output"

EXPECTED=original "$runner" accuracy-check build/Accuracy revision
EXPECTED=measured "$runner" accuracy-check build/missing revision
[[ "$(cat checks)" == $'checked\nchecked' ]]
[[ "$(cat build/accuracy/job.jsonl)" == original ]]
[[ "$(sort -u output | wc -l)" -eq 2 ]]
while IFS='=' read -r key run; do
    [[ "$key" == directory && -f "$run/candidate/job.jsonl" && -f "$run/base/job.jsonl" ]]
done < output
