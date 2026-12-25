#!/usr/bin/env bash
#
# Signs Aria.app from the inside out, so each seal covers the final
# signatures below it.
#
# Usage: sign.sh <Aria.app> [identity]
set -euo pipefail

app="${1:?usage: sign.sh <Aria.app>}"
identity="${2:-$("$(dirname "${BASH_SOURCE[0]}")/identity.sh")}"
# Notarization needs the hardened runtime and a timestamp. Ad-hoc code gets
# neither. It has no Team ID, so the runtime would refuse the daemon's dylib.
if [ "$identity" = - ]; then
    sign() { codesign --force --sign - "$@"; }
else
    sign() { codesign --force --options runtime --timestamp --sign "$identity" "$@"; }
fi
find "$app/Contents" -type f -name '*.dylib' -not -path '*/Resources/*' | while read -r library; do
    sign "$library"
done
sparkle="$app/Contents/Frameworks/Sparkle.framework"
sign "$sparkle/Versions/B/XPCServices/Installer.xpc"
sign --preserve-metadata=entitlements "$sparkle/Versions/B/XPCServices/Downloader.xpc"
sign "$sparkle/Versions/B/Autoupdate"
sign "$sparkle/Versions/B/Updater.app"
sign "$sparkle"
# Without the entitlement, recording is silent and macOS never asks. The
# app needs it too: a daemon the app spawns itself is charged to the app.
entitlements="$(dirname "${BASH_SOURCE[0]}")/aria.entitlements"
sign "$app/Contents/Library/Input Methods/AriaInputMethod.app"
sign --entitlements "$entitlements" "$app/Contents/Helpers/Aria.app"
sign --entitlements "$entitlements" "$app"
