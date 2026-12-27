#!/usr/bin/env bash
#
# Builds the aria binary, then packs it with every license it ships under into
# a tarball in dist/.
#
# Usage: release.sh <version>, after `just notices`
set -euo pipefail

version="${1:?usage: release.sh <version>}"
cd "$(dirname "${BASH_SOURCE[0]}")/../.."

if [ "$(uname -sm)" != "Linux x86_64" ]; then
    echo "release.sh builds on Linux x86_64 only" >&2
    exit 1
fi

export GGML_NATIVE=OFF
cargo build --locked --profile dist --bin aria
stage="target/linux-stage/aria-$version"
rm -rf target/linux-stage
mkdir -p "$stage/bin" "$stage/share/doc/aria" "$stage/share/udev"
cp target/dist/aria "$stage/bin/"
cp scripts/linux/70-aria-input.rules "$stage/share/udev/"
cp LICENSE-GPL target/THIRD-PARTY-LICENSES.md "$stage/share/doc/aria/"
mkdir -p dist
tar -czf dist/aria-linux-x86_64.tar.gz -C target/linux-stage "aria-$version"
