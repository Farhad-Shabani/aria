#[cfg(target_os = "macos")]
pub mod accessibility;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod app_audio;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod call_site;
pub mod delivery;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod feedback;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod hotkey;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod power;
#[cfg(target_os = "macos")]
mod process;
pub mod runtime;
#[cfg(feature = "secret")]
pub mod secret;
#[cfg(feature = "sqlite")]
pub mod sqlite;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod system_audio;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod volume;

pub const MAC_APP_BUNDLE_ID: &str = "io.github.farhad-shabani.aria.mac";
