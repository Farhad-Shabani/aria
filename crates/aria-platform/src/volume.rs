//! Whether a folder is where a volume is mounted.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub use linux::is_volume_root;
#[cfg(target_os = "macos")]
pub use macos::is_volume_root;
