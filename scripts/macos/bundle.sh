#!/usr/bin/env bash
#
# Puts the daemon from Cargo's output directory inside Aria.app, then signs the bundle.
#
# The daemon gets its own bundle, so its permissions show Aria's name and
# icon. Helpers/aria links to it for the CLI. The dylib sits beside it for
# the @executable_path rpath.
#
# Usage: bundle.sh <Aria.app> [profile]
set -euo pipefail

app="${1:?usage: bundle.sh <Aria.app> [profile]}"
profile="${2:-release}"
scripts="$(dirname "${BASH_SOURCE[0]}")"
root="$(cd "$scripts/../.." && pwd)"
artifacts="${CARGO_TARGET_DIR:-$root/target}/$profile"
helpers="$app/Contents/Helpers"
daemon="$helpers/Aria.app/Contents"

# Runs before Helpers/ changes, so a refused identity leaves the helper in place.
identity="$("$scripts/identity.sh")"
# Only this script writes Helpers/, so a rebuild starts it clean.
rm -rf "$helpers"
mkdir -p "$daemon/MacOS" "$daemon/Resources"
cp -L "$artifacts/aria" "$artifacts/libwebgpu_dawn.dylib" "$daemon/MacOS/"
cp "$app/Contents/Resources/Aria.icns" "$daemon/Resources/"
# The binary embeds this plist too, so both carry one identity.
cp "$root/crates/aria/Info.plist" "$daemon/Info.plist"
plutil -insert CFBundleExecutable -string aria "$daemon/Info.plist"
plutil -insert CFBundlePackageType -string APPL "$daemon/Info.plist"
plutil -insert CFBundleIconFile -string Aria "$daemon/Info.plist"
plutil -insert LSUIElement -bool true "$daemon/Info.plist"
ln -s Aria.app/Contents/MacOS/aria "$helpers/aria"
"$scripts/sign.sh" "$app" "$identity"
