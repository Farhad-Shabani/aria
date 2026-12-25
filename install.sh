#!/usr/bin/env bash
# Installs Aria from ARIA_DIST, the release folder this script sits in, or else
# the latest GitHub release, once the download matches SHA256SUMS.
#   macOS: installs Aria.app and opens it. Aria's setup adds the aria command.
#   Linux: installs the aria command and hands off to `aria setup`, passing it
#          every argument.
# Re-running upgrades in place and keeps the setup answers. `--uninstall`
# removes Aria and leaves ~/.aria, models included, alone. It prints how to
# remove what needs sudo: the aria command link on macOS, the input rule on Linux.
set -euo pipefail

repo=Farhad-Shabani/aria
releases="https://github.com/$repo/releases"
# Read at top level, since some bash versions report "main" inside a function
# piped in.
script="${BASH_SOURCE[0]:-}"

bin_dir="$HOME/.local/bin"
lib_dir="$HOME/.local/lib/aria"
input_rule=/etc/udev/rules.d/70-aria-input.rules

apps=/Applications
app="$apps/Aria.app"
new_app="$apps/.Aria.app.new"
# Where Aria Setup links the aria command.
link=/usr/local/bin/aria
# Aria copies this out of its app, so it outlives the app.
input_method="$HOME/Library/Input Methods/AriaInputMethod.app"
# Any notarized app can be named Aria.app, so the signature must carry Aria's
# app ID and its developer's team.
requirement='anchor apple generic and identifier "io.github.farhad-shabani.aria.mac" and certificate leaf[subject.OU] = "U72MF982D2"'

fail() { echo "error: $*" >&2; exit 1; }
has_tty() { (: </dev/tty) 2>/dev/null; }
download() { curl --proto '=https' --tlsv1.2 --fail --location --retry 3 "$@"; }

detect_platform() {
    case "$(uname -sm)" in
        "Darwin arm64") os=macos file=Aria.dmg ;;
        "Linux x86_64") os=linux file=aria-linux-x86_64.tar.gz ;;
        *) fail "Aria runs on Apple silicon Macs and x86_64 Linux, not $(uname -sm)" ;;
    esac
}

# Whether SHA256SUMS in folder $1 lists file $2 with its current hash.
checksum_matches() {
    local sha256=(sha256sum)
    if [ "$os" = macos ]; then
        sha256=(shasum -a 256)
    fi
    (cd "$1" && awk -v name="$2" '$2 == name' SHA256SUMS | "${sha256[@]}" --check --quiet -)
}

cleanup() {
    if [ "${mounted:-}" = true ] && ! hdiutil detach -quiet -force "$mount"; then
        echo "note: couldn't detach $mount; it goes at the next restart" >&2
        return 0
    fi
    rm -rf "$work"
}

# Puts $file in the private $work and checks it there, so no one can swap it
# after the check.
fetch() {
    # Piped into bash, the script has no folder, so it never reads the caller's
    # working directory as a release. A folder counts only when its SHA256SUMS
    # lists this exact script, so a download from a release that shipped a
    # different script is skipped.
    local dist="${ARIA_DIST:-}" dir
    if [ -z "$dist" ] && [ -n "$script" ]; then
        dir=$(cd "$(dirname "$script")" && pwd)
        if checksum_matches "$dir" "$(basename "$script")" 2>/dev/null; then
            dist=$dir
        fi
    fi
    if [ -z "$dist" ]; then
        # One tag for both downloads, so a release published mid-install can't split them.
        local tag
        tag=$(download --silent --show-error --head --output /dev/null --write-out '%{url_effective}' "$releases/latest")
        case "$tag" in
            */releases/tag/*) ;;
            *) fail "no published release at $releases" ;;
        esac
        local base="$releases/download/${tag##*/}"
        download --silent --show-error --output "$work/SHA256SUMS" "$base/SHA256SUMS"
        download --progress-bar --output "$work/$file" "$base/$file"
    else
        for name in SHA256SUMS "$file"; do
            [ -f "$dist/$name" ] || fail "no $name in $dist; set ARIA_DIST to a release folder"
        done
        cp "$dist/SHA256SUMS" "$dist/$file" "$work/"
    fi
    checksum_matches "$work" "$file" || fail "$file doesn't match its checksum; nothing was installed"
}

# A running daemon keeps the socket and runs the old binary. Its pid is in the
# lock file, which covers a daemon started by hand as well as by a service.
stop_daemon() {
    local lock="${ARIA_RUNTIME_DIR:-$HOME/.aria/daemon}/daemon.lock" pid
    [ -r "$lock" ] || return 0
    pid=$(cat "$lock" 2>/dev/null || true)
    case "$pid" in ''|*[!0-9]*) return 0 ;; esac
    # The daemon never clears the lock, so after a crash or restart its pid may
    # belong to another process.
    case "$(ps -o comm= -p "$pid" 2>/dev/null)" in
        aria|*/aria) ;;
        *) return 0 ;;
    esac
    kill "$pid" 2>/dev/null || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        kill -0 "$pid" 2>/dev/null || return 0
        sleep 1
    done
    fail "the daemon (pid $pid) did not stop; stop it, then rerun"
}

offer_input_rule() {
    local rule="$lib_dir/share/udev/70-aria-input.rules" answer=
    if [ ! -f "$rule" ] || cmp -s "$rule" "$input_rule"; then
        return 0
    fi
    echo "The hotkey reads your keyboard directly. A udev rule gives the logged-in"
    echo "user access to keyboards, mice and touchpads. Aria only reads them, but"
    echo "every program you run could read every key and inject input."
    if has_tty; then
        printf 'Install %s with sudo? [y/N] ' "$input_rule"
        read -r answer </dev/tty || answer=
    fi
    case "$answer" in
        [yY]*)
            if ! { sudo install -m 0644 "$rule" "$input_rule" \
                && sudo udevadm trigger --subsystem-match=input --action=change; }; then
                echo "the input rule was not installed; \`aria doctor\` shows how to add it later" >&2
            fi
            ;;
        *) echo "skipped the input rule; \`aria doctor\` shows how to add it later" ;;
    esac
}

install_linux() {
    local upgrade=false resolved
    [ -d "$lib_dir" ] && upgrade=true

    # Unpacks beside the old install, so a failed extract leaves it in place.
    rm -rf "$lib_dir.new"
    mkdir -p "$bin_dir" "$lib_dir.new"
    tar -xzf "$work/$file" --strip-components=1 -C "$lib_dir.new"
    stop_daemon
    rm -rf "$lib_dir"
    mv "$lib_dir.new" "$lib_dir"
    ln -sfn "$lib_dir/bin/aria" "$bin_dir/aria"
    echo "installed $lib_dir"

    case ":$PATH:" in
        *":$bin_dir:"*) ;;
        *) echo "note: add $bin_dir to PATH" ;;
    esac
    resolved=$(command -v aria || true)
    if [ -n "$resolved" ] && [ "$resolved" != "$bin_dir/aria" ]; then
        echo "note: PATH resolves aria to $resolved; put $bin_dir first"
    fi

    offer_input_rule

    # A settings file alone may come from dotfiles, so only an upgrade skips setup's
    # questions.
    if [ "$upgrade" = true ] && [ -f "$HOME/.aria/settings.toml" ]; then
        case " $* " in *" --yes "*) ;; *) set -- --yes "$@" ;; esac
        case " $* " in *" --skip-models "*) ;; *) set -- --skip-models "$@" ;; esac
    fi
    # Piped into bash, stdin is the script, so setup's prompts read the terminal.
    if [ ! -t 0 ] && has_tty; then
        "$bin_dir/aria" setup "$@" </dev/tty
    else
        "$bin_dir/aria" setup "$@"
    fi
}

uninstall_linux() {
    if [ -e "$bin_dir/aria" ] || [ -L "$bin_dir/aria" ]; then
        "$bin_dir/aria" service uninstall \
            || echo "warning: the daemon is still registered; run \`aria service uninstall\`" >&2
    fi
    stop_daemon
    rm -rf "$lib_dir"
    rm -f "$bin_dir/aria"
    echo "removed aria; ~/.aria and its models were left alone"
    if [ -e "$input_rule" ]; then
        echo "note: remove the hotkey's input rule with \`sudo rm $input_rule\`"
    fi
}

# Homebrew keeps its own record of Aria.app and would fight over it.
check_brew() {
    local prefix
    prefix=$(brew --prefix 2>/dev/null) || return 0
    [ ! -d "$prefix/Caskroom/aria" ] \
        || fail "Homebrew manages Aria here; run \`brew $1 --cask aria\` instead"
}

check_macos() {
    [ $# -eq 0 ] || fail "on macOS, install.sh takes only --uninstall; Aria runs setup when it opens"
    [ "$(sw_vers -productVersion | cut -d. -f1)" -ge 15 ] || fail "Aria needs macOS 15 or later"
    check_brew upgrade
    [ -w "$apps" ] || fail "you can't write to $apps; install from an administrator account"
}

# A signal, unlike AppleScript, needs no permission to control Aria. Runs
# before stop_daemon, since a running app starts the daemon again.
quit_app() {
    local binary="$app/Contents/MacOS/Aria"
    pkill -U "$(id -u)" -f "^$binary" || return 0
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        pgrep -q -U "$(id -u)" -f "^$binary" || return 0
        sleep 1
    done
    fail "Aria didn't quit; quit it, then rerun"
}

install_macos() {
    mount="$work/mount"
    mkdir "$mount"
    hdiutil attach -quiet -readonly -nobrowse -noautoopen -mountpoint "$mount" "$work/$file"
    mounted=true
    # curl sets no quarantine flag, so Gatekeeper would never check the app.
    if ! { codesign --verify --deep --strict -R="$requirement" "$mount/Aria.app" \
        && spctl --assess --type execute "$mount/Aria.app"; }; then
        fail "Aria.app isn't signed and notarized by its developer; nothing was installed"
    fi

    # Copies beside the old app, so a failed copy leaves it in place.
    rm -rf "$new_app"
    ditto "$mount/Aria.app" "$new_app"
    quit_app
    stop_daemon
    rm -rf "$app"
    mv "$new_app" "$app"
    echo "installed $app"

    open "$app" || echo "note: open Aria from Applications to finish setup"
}

uninstall_macos() {
    check_brew uninstall
    if [ -d "$app" ]; then
        quit_app
        stop_daemon
        rm -rf "$app"
    fi
    pkill -U "$(id -u)" -f "^$input_method/" || true
    rm -rf "$input_method"
    echo "removed Aria; ~/.aria and its models were left alone"
    if [ "$(readlink "$link" || true)" = "$app/Contents/Helpers/aria" ]; then
        echo "note: remove the aria command with \`sudo rm $link\`"
    fi
}

# Everything runs from here, so a download cut short runs nothing.
main() {
    detect_platform
    # Aria.app runs as you, and sudo would leave the app owned by root.
    if [ "$os" = macos ] && [ "$(id -u)" -eq 0 ]; then
        fail "run this as yourself, not with sudo"
    fi
    if [ "${1:-}" = --uninstall ]; then
        case "$os" in
            macos) uninstall_macos ;;
            linux) uninstall_linux ;;
        esac
        return
    fi
    work=$(mktemp -d)
    trap cleanup EXIT
    case "$os" in
        macos) check_macos "$@"; fetch; install_macos ;;
        linux) fetch; install_linux "$@" ;;
    esac
}

main "$@"
