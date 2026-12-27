# Aria

Local, privacy-first voice assistant: a Rust daemon, its CLI, the macOS app,
and the speech toolkit crates they are built from.

## Commands

Run from the repository root. `justfile` owns commands; Cargo manifests own
package names and engine features. `just check` enables all features on
macOS. The scoped recipes use default features.

| Task | Command |
|------|---------|
| Final check, once the work or review fixes are done | `just rust-lint <package>` and `just rust-test <package>`, for each changed package and each package that uses the changed code |
| Final check, when `proto/` or the sidecar changed | `just proto-check` / `just support-check` |
| Whole-workspace check, only when asked | `just check` = `proto-check` + `rust-native` + `support-check` |
| Check then lint one package, while editing | `just rust-check <package>`, `just rust-lint <package>` |
| Test one package | `just rust-test <package> [filter]` |
| Rust part of the gate, every package | `just rust-native` |
| Shell and sidecar part of the gate | `just support-check` |
| macOS app formatting and tests | `just swift-check` |
| Build `Aria.app` with the daemon inside | `just app` |
| Affected cross-target gate | `just rust-wasm` / `just rust-linux` / `just rust-ios` |
| Build the CLI | `cargo build --release --bin aria` |
| Build / serve books | `just book` / `just book-serve` |

## Runtime Pitfalls

- The source-built CLI is `target/release/aria`. A running daemon outlives a
  rebuild; restart it using the intended binary before checking live behavior.
- The service reloads `~/.aria/settings.toml` within a second, and keys marked
  restart wait for a restart.
- Every setting goes through `settings::modify`, and every key through the table
  in `crates/aria-settings/src/keys.rs`. Keep client-local presentation choices with the client.
  Reject unknown keys.
- System transcription and voice tracking read separate
  `RecordingReader::fork()` readers. Preserve the lag and drain bounds in
  `crates/aria-voice/src/system_transcription/track.rs`.
- Setup, model downloads, recording, installation, and service changes have
  side effects. Validate documentation with help output and dry-runs.

## macOS App

- Edit `clients/project.yml`, then run `just swift-project`; keep personal signing
  in ignored `clients/project.local.yml`. Regenerate protocol stubs with
  `just proto-swift`; never hand-edit `clients/Generated/`.
- Preserve Swift 6 mode; get approval for per-target opt-outs. Keep UI state on
  `@MainActor` and explicitly hop there from off-main callbacks.
- Explain the safety invariant for every `nonisolated(unsafe)` or
  `@unchecked Sendable` use.
- Never log audio or transcripts; mark log values `.public` only if nonpersonal.
  Show plain error messages to users; avoid force-unwraps, `try!`, and
  `fatalError` in production paths.
- Keep decision logic separate from OS effects so XCTest can cover it without
  live audio, sockets, or devices. Add protocols only for actual substitution.
- Use `just swift-fix` for formatting.

## Tests

- Rust unit tests live beside their modules; integration tests live in each
  Cargo package's `tests/`. Keep fixtures with their consuming package.
- The optional Python sidecar uses `uv` without a root Python project or
  activated environment. `just support-check` runs its checks.

## Licensing

- `crates/aria`, the other application crates (`aria-daemon`, `aria-voice`,
  `aria-indexer`, `aria-assistant`, `aria-settings`, `aria-platform`,
  `aria-provider`), `crates/aria-bench`, `crates/aria-bench-driver`, and the
  macOS app are GPL-3.0-only. The library crates
  and `proto/` are Apache-2.0; keep the application crates out of their
  dependencies.
- Files that draw the Aria logo fall under `assets/brand/LICENSE`, not GPL.
  List any new one there and give it the same header.
- Put a copied third-party file's notice in its crate's
  `THIRD-PARTY-NOTICES.md`, and link that file from the root one. Outside
  published crates, the root file holds the full notice. If the `aria` binary
  embeds the file, add its crate's notices to `just notices`.

## Maintaining Instructions

- Add rules only for recurring, non-obvious mistakes, with a concrete action.
- Scope rules to the work they affect. Link to detailed references; leave file
  inventories and API descriptions to the code.
- During feature or fix work, suggest rule additions for review instead of
  editing instructions incidentally.
