#!/usr/bin/env bash
set -euo pipefail

commit=$(git rev-parse --short HEAD)
status=$(git status --porcelain)
dirty=false
if [ -n "$status" ]; then
    dirty=true
fi
# Select both packages even for the driver alone so Cargo can reuse dependencies with matching features.
ARIA_BENCH_DRIVER_LABEL=HEAD \
ARIA_BENCH_DRIVER_COMMIT="$commit" \
ARIA_BENCH_DRIVER_DIRTY="$dirty" \
CARGO_TARGET_DIR=target \
    cargo build --locked --release -p aria-bench-driver -p aria-bench --bin aria-bench-driver "$@"

drivers="$PWD/build/drivers"
mkdir -p "$drivers"
stage=$(mktemp -d "$drivers/.HEAD.XXXXXXXX")
cleanup() {
    if [ -d "$stage/old" ] && [ ! -e "$drivers/HEAD" ]; then
        mv "$stage/old" "$drivers/HEAD"
    fi
    rm -rf "$stage"
}
trap cleanup EXIT
mkdir "$stage/new"
shopt -s nullglob
cp target/release/aria-bench-driver target/release/*.dylib target/release/*.so "$stage/new/"
if [ -e "$drivers/HEAD" ]; then
    mv "$drivers/HEAD" "$stage/old"
fi
mv "$stage/new" "$drivers/HEAD"
echo "$drivers/HEAD/aria-bench-driver"
