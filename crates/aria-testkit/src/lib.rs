//! Test and bench support for the Aria daemon and CLI.
//!
//! `run_catalog` runs the `aria` binary against a scenario catalog, one test
//! per case, each in a sandbox with its own home. Cases only speak the
//! product's public contract: settings file, CLI, exit status, stdout, stderr.
//! The case format is documented beside the catalog, in
//! `crates/aria/tests/cases/README.md`.
//!
//! `artifact` and `stats` spawn nothing. Benches use them to record and
//! summarize a run.

pub mod artifact;
mod catalog;
mod daemon;
pub mod inputs;
mod log;
pub mod own_voice;
mod ready;
mod runner;
mod sandbox;
pub mod stats;

pub use catalog::CatalogError;
pub use ready::{ReadyError, wait_until_ready};
pub use runner::run_catalog;
#[cfg(target_os = "macos")]
pub use sandbox::create_login_keychain;
pub use sandbox::{Sandbox, SandboxError, toml_string};
