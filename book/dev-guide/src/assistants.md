{{#title Add an assistant to the Aria app - Using Aria Libraries}}

# Add an assistant

Add an assistant to the Aria app by implementing one trait and registering one
ID. Settings and `aria assistant` then show it, check it, and sign it in from
what the trait says. The app's crates have their own
[license](./introduction.md#licensing).

## Implement the trait

Implement `Assistant` in
[`crates/aria-assistant/src/chat/mod.rs`](https://github.com/Farhad-Shabani/aria/blob/main/crates/aria-assistant/src/chat/mod.rs):

| Item | Gives the app |
|---|---|
| `Session` | Chat sessions returned by `open` |
| `KIND` | What every client says about the assistant |
| `check_ready` | Its status in Settings and `aria assistant status` |
| `sign_in` | **Sign In** and `aria assistant sign-in` |
| `models` | The **Model** choices and `aria assistant models` |
| `open` | Chats, one prompt per turn |
| `run_prompt` | Prompts, with no tools |

`ClaudeCodeAssistant` and `CodexAssistant` in `chat/assistants.rs` share the
`Cli` enum and `CliSession`. Join them with a `Cli` variant, or bring your own
`Session` type as `LocalAssistant` does.

## Describe its command-line app

`KIND` is an `AssistantKind`: `CommandLineApp` with the fields below, or
`ModelServer` for an assistant that runs no app. The daemon sends it to
Settings with every status. `aria` reads the same value, compiled in.

| Field | Clients use it to |
|---|---|
| `install_url` | Open or print the install page |
| `sign_in_methods` | Offer **Sign In**, and **Use Device Code** when listed |
| `browser` | Open the sign-in page only when the app hands one over |
| `exclusive` | Say that a sign-in stops another one |
| `permission` | Say what to do when an account refuses a code |
| `terminal` | Name the terminal sign-in, and warn if it signs you out |
| `status_command` | Name the read-only status check |

`sign_in` must accept every method listed. The daemon refuses any other
method before it reaches your assistant.

A test in `chat/assistants.rs` checks each field against Settings. A third kind
needs a new case there, in the proto, and in clients.

## Register its ID

1. In `crates/aria-settings/src/config.rs`, add a variant to `AssistantId`.
2. Add it to `ALL`, `name`, and `display_name` there (`aria-settings` tests
   catch a missing `ALL` entry).
3. In `crates/aria-settings/src/keys.rs`, add its name to the `assistant.id`
   choices and description.
4. In `proto/aria/daemon/v1/chat.proto`, add the value to `AssistantId`.
5. Regenerate the Swift stubs:

   ```sh
   just proto-swift
   ```

6. Find the places that must name your assistant:

   ```sh
   cargo check --workspace --all-targets
   ```

Each place below fails with `non-exhaustive patterns`, one crate at a time.
Run the command again after each fix:

- `needs_model` in `aria-settings`.
- `AssistantKind::of` and `validate_offer` in `aria-assistant`.
- `models`, `check_ready`, `sign_in_cli`, and `execute` in the daemon's
  `chat/runtime.rs`.
- Both `AssistantId` conversions in `ipc/protocol.rs`, plus the daemon's
  `service/chat.rs` tests.

To let Settings search find it, add its name to the `assistant` keywords in
`clients/Aria/Settings/SettingsRow.swift`.

## Check what it hands over

**A sign-in page or code lets whoever holds it finish the sign-in.** Aria
checks each one twice before anyone sees it: in the daemon, then in the client.
Until you add rules, both refuse everything it sends. Skip this if your
assistant opens its own browser.

Add the rules in two places:

- `validate_offer` in `crates/aria-assistant/src/chat/sign_in/mod.rs`,
  for the daemon and the CLI.
- `SignInDestination` in `clients/Aria/Settings/Panes/SignInAttempt.swift`,
  for Settings.

## Try it

Run the tests, build `aria`, and restart the daemon with the new build. Check
your assistant by its `name`:

```sh
cargo test -p aria-settings -p aria-assistant -p aria-daemon -p aria
cargo build --release --bin aria
target/release/aria assistant status --assistant NAME
```

You should see its status, and its install page while its app is missing.

Next, look up each engine and its model files in
[Engines and models](./engines.md).
