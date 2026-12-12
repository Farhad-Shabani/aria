# Aria development task runner
# Optional inference sidecar owned by the Rust STT crate
sidecar := "crates/aria-stt/src/parakeet_mlx/parakeet_mlx.py"
sidecar_tests := "crates/aria-stt/tests/test_parakeet_mlx_sidecar.py"

# Everyday

# Run Rust and supporting-tool checks
check: proto-check rust-native support-check

# Run workspace tests
test: rust-test-all

# Check Rust formatting and lints
lint: rust-format rust-deps rust-lint-all

# Format Rust and Cargo manifests
fix:
    cargo fmt --all
    taplo format --config taplo.toml

# Check integration scripts and the optional MLX sidecar
support-check:
    bash integrations/test.sh
    uvx ruff@0.17.0 check {{ sidecar }} {{ sidecar_tests }}
    uvx ruff@0.17.0 format --check {{ sidecar }} {{ sidecar_tests }}
    uv run --no-project --with pytest pytest -q {{ sidecar_tests }}

# Rust: fast feedback

# Quickly check one Rust package
rust-check package="aria":
    cargo check --locked -p {{ package }}

# Check format, then lint one Rust package
rust-lint package="aria":
    cargo fmt -p {{ package }} -- --check
    cargo clippy --locked -p {{ package }} --all-targets -- -D warnings

# Quickly test one Rust package, optionally with a test filter
rust-test package="aria" *args:
    cargo test --locked -p {{ package }} {{ args }}

# Run the acceptance cases, serving ones included
rust-acceptance *args:
    #!/usr/bin/env bash
    set -euo pipefail
    model="$(just test-model)"
    ARIA_TEST_WHISPER_MODEL="$model" cargo test --locked -p aria --test acceptance {{ args }}

# Rust: full and cross-target gates

rust_native_features := if os() == "macos" { "--all-features" } else { "" }

# Check the complete Rust workspace for the native host
rust-native: rust-format rust-deps rust-lint-all rust-test-all

# Check dependency usage, unlinked Rust files, advisories, and licenses
rust-deps:
    cargo shear --locked --deny-warnings
    cargo deny --locked check

# Check Rust and TOML formatting
rust-format:
    taplo format --check --config taplo.toml
    cargo fmt --all --check

# Clippy already compiles the front-end; a separate check would compile it twice.
# Check compilation and lints across the complete Rust workspace
rust-lint-all:
    cargo clippy --locked --workspace --all-targets {{ rust_native_features }} -- -D warnings

# Run all Rust tests. `--all-targets` leaves out doctests, so they run on their own.
rust-test-all:
    cargo test --locked --workspace --all-targets {{ rust_native_features }}
    cargo test --locked --workspace --doc {{ rust_native_features }}

# Check every optional feature on its own
rust-features: rust-kit-features rust-stt-features rust-tts-features rust-wake-features

# Check the toolkit's hardware and model features one at a time
rust-kit-features:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo check --locked -p aria-kit --no-default-features --all-targets
    for feature in microphone onnx playback silero; do
        cargo check --locked -p aria-kit --no-default-features --all-targets --features "$feature"
    done

# Check STT engines without relying on another engine's features
rust-stt-features:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo check --locked -p aria-stt --no-default-features --all-targets
    for engine in parakeet moonshine nemotron whisper whisper-candle parakeet-mlx; do
        cargo check --locked -p aria-stt --no-default-features --all-targets --features "$engine"
    done
    if [ "$(uname -s)" = Darwin ]; then
        cargo check --locked -p aria-stt --no-default-features --all-targets --features parakeet-gpu
    fi

# Check TTS engines without relying on another engine's features
rust-tts-features:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo check --locked -p aria-tts --no-default-features --all-targets
    for engine in kokoro qwen system; do
        cargo check --locked -p aria-tts --no-default-features --all-targets --features "$engine"
    done
    if [ "$(uname -s)" = Darwin ]; then
        for acceleration in qwen-accelerate qwen-metal; do
            cargo check --locked -p aria-tts --no-default-features --all-targets --features "$acceleration"
        done
    fi

# Check wake engines without relying on another engine's features
rust-wake-features:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo check --locked -p aria-wake --no-default-features --all-targets
    for engine in livekit openwakeword; do
        cargo check --locked -p aria-wake --no-default-features --all-targets --features "$engine"
    done

# Prove the browser pipeline still compiles for wasm
rust-wasm:
    cargo check --locked -p aria-kit -p aria-stt -p aria-web --features aria-stt/whisper-candle --target wasm32-unknown-unknown

# Check iOS text delivery and its platform dependencies
rust-ios:
    cargo check --release --locked -p aria-platform --lib --target aarch64-apple-ios

# Rosetta loses spawn errors. Native ARM needs Clang and FP16 for its kernels.
rust_linux_platform := if arch() == "aarch64" { "linux/arm64" } else { "linux/amd64" }

# Check the complete Rust workspace on Linux
rust-linux:
    docker run --rm --init --platform {{ rust_linux_platform }} \
        -v {{ justfile_directory() }}:/src \
        -v aria-linux-cargo:/usr/local/cargo/registry \
        -v aria-linux-native-target:/target \
        -e CARGO_TARGET_DIR=/target \
        -e CARGO_INCREMENTAL=0 \
        -e CARGO_PROFILE_DEV_DEBUG=0 \
        -e CARGO_PROFILE_TEST_DEBUG=0 \
        -e 'CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS=-C target-feature=+fp16' \
        -e CC=clang -e CXX=clang++ \
        -w /src rust:1-trixie \
        bash -c "apt-get update -qq \
            && apt-get install -y -qq cmake clang libasound2-dev pkg-config espeak-ng xvfb xauth \
            && rustup component add clippy \
            && cargo clippy --locked --workspace --all-targets -- -D warnings \
            && setpriv --bounding-set=-dac_override,-dac_read_search \
                xvfb-run -a -s '-screen 0 1280x1024x24 -noreset' cargo test --locked --workspace --all-targets"

# Rust: build artifacts

# Remove Rust build artifacts; pass Cargo selectors or --dry-run as needed
rust-clean *args:
    cargo clean {{ args }}

# Swift: the macOS app

swift_srcs := "clients/Aria clients/Shared clients/Tests"
# Extra xcodebuild settings. CI passes ARIA_WARNINGS_AS_ERRORS=YES. Local
# builds leave it off, since a newer Xcode may warn about more.
swift_settings := ""

# Run the macOS app checks
swift-check: swift-format swift-stubs swift-test

# Check Swift formatting and lints (swift-format ships in the Xcode toolchain)
swift-format:
    swift format lint --strict --parallel --recursive {{ swift_srcs }}

# Auto-fix Swift formatting
swift-fix:
    swift format --in-place --parallel --recursive {{ swift_srcs }}

# Regenerate the gitignored Xcode project from project.yml. XcodeGen has no
# optional includes, so seed an empty signing overlay when none exists.
# Builds use only the committed Package.resolved, as Cargo builds --locked.
# XcodeGen leaves that file in place.
# Generate the Xcode project
swift-project:
    test -f clients/project.local.yml || printf '{}\n' > clients/project.local.yml
    cd clients && xcodegen generate

# Run the macOS app tests. Packages go to clients/build/SourcePackages, which
# CI caches.
swift-test: swift-project
    cd clients && xcodebuild test -project Aria.xcodeproj -scheme Aria \
        -destination "platform=macOS,arch=$(uname -m)" -onlyUsePackageVersionsFromResolvedFile \
        -clonedSourcePackagesDirPath build/SourcePackages \
        CODE_SIGNING_ALLOWED=NO {{ swift_settings }} -quiet

version := `sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1`

# Build Aria.app with the daemon inside, into clients/build/mac
app profile="dist" configuration="Release": swift-project
    cargo build --locked --profile {{ profile }} --bin aria
    cd clients && xcodebuild -project Aria.xcodeproj -scheme Aria \
        -configuration {{ configuration }} -derivedDataPath build/mac -onlyUsePackageVersionsFromResolvedFile \
        ARCHS=$(uname -m) \
        CODE_SIGNING_ALLOWED=NO MARKETING_VERSION={{ version }} CURRENT_PROJECT_VERSION={{ version }} -quiet build
    scripts/macos/bundle.sh clients/build/mac/Build/Products/{{ configuration }}/Aria.app {{ profile }}
    scripts/macos/check-minos.sh clients/build/mac/Build/Products/{{ configuration }}/Aria.app

# Build Aria.app faster for local testing, without fat LTO or Swift optimization
app-dev: (app "release" "Debug")

swift_resolved := "clients/Aria.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved"
swift_plugins := "clients/build/protoc-plugins"

# Check schema formatting and conventions (Buf 1.75.0)
proto-check:
    buf format --diff --exit-code
    buf lint

# Generate Swift client stubs from the daemon protocol
proto-swift: (_swift-stubs "clients/Generated")

# Check the committed Swift stubs match the daemon protocol
swift-stubs: (_swift-stubs "clients/build/stubs")
    diff -r clients/build/stubs clients/Generated

# Only protos the Swift clients consume. Health comes along so clients can probe
# the daemon. The Rust side gets its own copy from tonic-health.
_swift-stubs out: _swift-plugins
    rm -rf {{ out }}/Messages {{ out }}/Rpc
    mkdir -p {{ out }}/Messages {{ out }}/Rpc
    protoc --proto_path=proto \
        --plugin={{ swift_plugins }}/build/release/protoc-gen-swift \
        --plugin={{ swift_plugins }}/build/release/protoc-gen-grpc-swift-2 \
        --swift_out={{ out }}/Messages \
        --swift_opt=Visibility=Public,FileNaming=DropPath \
        --grpc-swift-2_out={{ out }}/Rpc \
        --grpc-swift-2_opt=Visibility=Public,Client=true,Server=false,FileNaming=DropPath \
        proto/aria/daemon/v1/chat.proto \
        proto/aria/daemon/v1/dictation.proto \
        proto/aria/daemon/v1/errors.proto \
        proto/aria/daemon/v1/events.proto \
        proto/aria/daemon/v1/history.proto \
        proto/aria/daemon/v1/hotkey.proto \
        proto/aria/daemon/v1/microphone.proto \
        proto/aria/daemon/v1/phone.proto \
        proto/aria/daemon/v1/settings.proto \
        proto/aria/daemon/v1/speaker.proto \
        proto/aria/daemon/v1/speech.proto \
        proto/aria/daemon/v1/transcription.proto \
        proto/aria/daemon/v1/vocabulary.proto \
        proto/aria/setup/v1/setup.proto \
        proto/grpc/health/v1/health.proto

# The plugins build at the app's pinned versions, so the stubs match the
# libraries the app links.
_swift-plugins:
    #!/usr/bin/env bash
    set -euo pipefail
    version=$(jq -er '.pins[] | select(.identity == "grpc-swift-protobuf") | .state.version' {{ swift_resolved }})
    source={{ swift_plugins }}/grpc-swift-protobuf-$version
    if [ ! -d "$source" ]; then
        git clone --quiet --depth 1 --branch "$version" \
            https://github.com/grpc/grpc-swift-protobuf.git "$source"
    fi
    cp {{ swift_resolved }} "$source/Package.resolved"
    for product in protoc-gen-swift protoc-gen-grpc-swift-2; do
        swift build --package-path "$source" --scratch-path {{ swift_plugins }}/build \
            -c release --only-use-versions-from-resolved-file --product "$product" --quiet
    done

# Word lists

# Rebuild the English words fuzzy matching leaves alone; a local SCOWL archive skips the download
english-words archive="":
    crates/aria-kit/scripts/english-words.sh {{ archive }}

# Release

# Write the aria binary's third-party licenses to target/THIRD-PARTY-LICENSES.md
notices:
    #!/usr/bin/env bash
    set -euo pipefail
    out=target/THIRD-PARTY-LICENSES.md
    mkdir -p target
    cargo about generate --locked -m crates/aria/Cargo.toml \
        -c licenses/about.toml -o "$out" licenses/about.hbs
    full_text() { printf '\n### %s\n\n```text\n' "$1"; cat "$2"; printf '```\n'; }
    # Retitles a crate's notices file as a section of this list.
    copied() { printf '\n'; sed "1s/.*/### $1/" "$2"; }
    # Retitles one `## SECTION` of a crate's notices file, for a crate whose
    # file also covers what the binary doesn't embed, such as test fixtures.
    section() {
        printf '\n### %s\n' "$1"
        awk -v title="## $2" '$0 == title { on = 1; next } /^## / { on = 0 } !on { next }
            $0 == "" { blanks++; next } { for (; blanks; blanks--) print ""; print }' "$3"
    }
    {
        # Must follow native.md, whose last section is Bundled data.
        cat licenses/native.md
        copied "OpenAI Whisper mel filter bank, in aria-stt" crates/aria-stt/THIRD-PARTY-NOTICES.md
        section "SCOWL word list, in aria-kit" "SCOWL word list" crates/aria-kit/THIRD-PARTY-NOTICES.md
        section "Silero VAD model, in aria-kit" "Silero VAD model" crates/aria-kit/THIRD-PARTY-NOTICES.md
        printf '\n## Full license texts\n'
        full_text "ONNX Runtime third-party notices" licenses/vendor/onnxruntime-notices.txt
    } >> "$out"

# Package Aria.app into a DMG in dist/, with its licenses
release-macos: app notices
    scripts/macos/release.sh

# Package the aria binary and its licenses into a tarball in dist/
release-linux: notices
    scripts/linux/release.sh {{ version }}

# Write dist/SHA256SUMS, the manifest install.sh reads
release-checksums:
    cp install.sh dist/install.sh
    cd dist && shasum -a 256 install.sh Aria.dmg aria-linux-x86_64.tar.gz > SHA256SUMS

# Evaluation and benchmarks

# Own-voice conversations read by LibriSpeech speakers, one owner per folder
own-voice-corpus owners="4":
    cargo run --locked --release -p aria-bench -- own-voice-corpus \
        --owners {{ owners }} \
        --out {{ justfile_directory() }}/build/own-voice

test_model_url := "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-tiny.en.bin"
test_model_sha256 := "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f"

# Fetch the Whisper model the acceptance cases run, and print its path
test-model directory=(cache_directory() / "aria-test-models"):
    #!/usr/bin/env bash
    set -euo pipefail
    model="{{ directory }}/ggml-tiny.en.bin"
    if [ ! -f "$model" ]; then
        mkdir -p "{{ directory }}"
        curl -sSfL --retry 3 -o "$model.part" "{{ test_model_url }}"
        mv "$model.part" "$model"
    fi
    echo "{{ test_model_sha256 }}  $model" | shasum -a 256 -c >&2
    chmod 644 "$model"
    echo "$model"

# Build the speech bench and HEAD's driver into build/drivers/HEAD
driver:
    #!/usr/bin/env bash
    set -euo pipefail
    dirty=false
    if [ -n "$(git status --porcelain)" ]; then
        dirty=true
    fi
    # Build together to avoid recompiling ONNX Runtime bindings.
    ARIA_BENCH_DRIVER_LABEL=HEAD \
    ARIA_BENCH_DRIVER_COMMIT="$(git rev-parse --short HEAD)" \
    ARIA_BENCH_DRIVER_DIRTY="$dirty" \
        cargo build --locked --release -p aria-bench -p aria-bench-driver
    drivers="{{ justfile_directory() }}/build/drivers"
    staged="$drivers/.HEAD.new.$$"
    retired="$drivers/.HEAD.old.$$"
    trap 'rm -rf "$staged" "$retired"' EXIT
    mkdir -p "$staged"
    shopt -s nullglob
    cp target/release/aria-bench-driver target/release/*.dylib target/release/*.so "$staged/"
    # A rename cannot replace a nonempty directory.
    if [ -e "$drivers/HEAD" ]; then
        mv "$drivers/HEAD" "$retired"
    fi
    mv "$staged" "$drivers/HEAD"
    echo "$drivers/HEAD/aria-bench-driver"

# Compare accuracy with a saved run or measure a missing baseline from a commit
accuracy-check base="" commit="":
    #!/usr/bin/env bash
    set -euo pipefail
    base={{quote(base)}}
    commit={{quote(commit)}}
    measure=false
    if [ -n "$base" ] && [ ! -d "$base" ]; then
        if [ -e "$base" ] || [ -L "$base" ] || [ -z "$commit" ]; then
            echo "error: no run folder at $base" >&2
            exit 1
        fi
        measure=true
    fi
    mkdir -p build
    run="$(mktemp -d build/accuracy.XXXXXXXX)"
    echo "Accuracy results in $run" >&2
    if [ -n "${GITHUB_OUTPUT:-}" ]; then
        echo "directory=$run" >> "$GITHUB_OUTPUT"
    fi
    just _accuracy-run "$run/candidate"
    if [ "$measure" = true ]; then
        just _fetch-commit "$commit"
        if ! git cat-file -e "$commit:crates/aria-bench-driver/Cargo.toml" 2>/dev/null; then
            echo "warning: $commit predates the speech bench, so the accuracy check is skipped" >&2
            exit 0
        fi
        driver="$(just _base-driver "$commit")"
        base="$run/measured"
        just _accuracy-run "$base" "$driver"
    elif [ -z "$base" ]; then
        echo "warning: no baseline given, so the accuracy check is skipped" >&2
        exit 0
    fi
    target/release/aria-bench stt score "$base" --out "$run/base"
    status=0
    for results in "$run"/candidate/*.jsonl; do
        target/release/aria-bench stt check "$results" \
            --baseline "$run/base/$(basename "$results")" \
            || status=$?
    done
    exit "$status"

_corpus-librispeech: driver
    target/release/aria-bench stt corpus build librispeech

_fetch-commit commit:
    #!/usr/bin/env bash
    set -euo pipefail
    commit={{quote(commit)}}
    if ! git cat-file -e "$commit^{commit}" 2>/dev/null; then
        git fetch --quiet --no-tags --depth 1 origin "$commit"
    fi

# The HEAD label keeps filenames consistent across builds.
_base-driver commit:
    #!/usr/bin/env bash
    set -euo pipefail
    commit={{quote(commit)}}
    root="{{ justfile_directory() }}"
    just _fetch-commit "$commit"
    source="$(mktemp -d)"
    trap 'git -C "$root" worktree remove --force "$source"' EXIT
    git worktree add --quiet --detach "$source" "$commit"
    # Sharing the target directory can make Cargo reuse the base build for HEAD.
    target="$root/target/base-driver"
    (
        cd "$source"
        ARIA_BENCH_DRIVER_LABEL=HEAD \
        ARIA_BENCH_DRIVER_COMMIT="$(git rev-parse --short HEAD)" \
        ARIA_BENCH_DRIVER_DIRTY=false \
        CARGO_TARGET_DIR="$target" \
            cargo build --locked --release -p aria-bench-driver >&2
    )
    staged="$root/build/base-drivers/HEAD"
    rm -rf "$staged"
    mkdir -p "$staged"
    shopt -s nullglob
    cp "$target"/release/aria-bench-driver "$target"/release/*.dylib "$target"/release/*.so "$staged/"
    echo "$staged/aria-bench-driver"

# CI runners may lack WebGPU support.
_accuracy-run directory driver="HEAD": _corpus-librispeech
    #!/usr/bin/env bash
    set -euo pipefail
    model="$(target/release/aria-bench stt model fetch parakeet)"
    target/release/aria-bench stt run \
        --driver {{quote(driver)}} \
        --depth model,pipeline \
        --backend parakeet \
        --model "$model" \
        --device cpu \
        --corpus librispeech \
        --out {{quote(directory)}}

# Measure streaming word error rates on LibriSpeech
bench-smoke *flags: _corpus-librispeech
    target/release/aria-bench stt run \
        --driver HEAD \
        --depth stream \
        --backend whisper,parakeet,nemotron \
        --corpus librispeech \
        {{ flags }}

# Speaker-label accuracy on synthesized conversations (decode-paced)
diarize-bench *flags:
    cargo run --locked --release -p aria-bench -- diarize {{ flags }}

# Speaker verification error rates over a trial list, and what the shipped
# cosine gates would cost on it. See crates/aria-bench-speaker/src/trials.rs for the
# list format; VoxCeleb's published lists work as they are.
# Measure speaker verification error rates
bench-speaker trials model="":
    cargo run --locked --release -p aria-bench-speaker -- {{ trials }} {{ model }}

# Check memory scoring and data adapters without model calls
test-memory:
    cargo test --release --locked -p aria-assistant --lib memory::eval
    cargo test --release --locked -p aria-testkit

# Memory effectiveness; live mode invokes the Claude CLI
bench-memory mode="offline" model="sonnet" repeats="3":
    ARIA_MEMORY_EVAL_MODE="{{ mode }}" ARIA_MEMORY_EVAL_MODEL="{{ model }}" \
        ARIA_MEMORY_EVAL_REPEATS="{{ repeats }}" \
        cargo test --release --locked -p aria-assistant --lib memory::eval::effectiveness -- \
        --ignored --exact --nocapture

# Daemon latency only; ARIA_BENCH_BASELINE selects a saved run to compare
bench-latency:
    cargo bench --locked --bench dictation_latency

# Headless time to first finalized text; stops capture after the first segment
bench-first-text:
    cargo bench --locked --bench first_text

# Recompare saved latency samples without inference; margin 0.1 allows a 10% slower median
bench-latency-compare baseline current margin="0":
    ARIA_BENCH_BASELINE="{{ absolute_path(baseline) }}" \
        ARIA_BENCH_COMPARE="{{ absolute_path(current) }}" \
        ARIA_BENCH_MAX_REGRESSION="{{ margin }}" cargo bench --locked --bench dictation_latency

# Documentation

# Build both books
book: book-user book-dev
    cp book/index.html book/sitemap.xml book/robots.txt build/

# Build user guide
book-user:
    mdbook build book/user-guide

# Build dev guide
book-dev:
    mdbook build book/dev-guide

# Serve user guide with live reload
book-serve guide="user-guide":
    mdbook serve book/{{ guide }}
