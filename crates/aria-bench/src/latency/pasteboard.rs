use std::io;
use std::time::{Duration, Instant};

use aria_kit::primitives::cancel::CancelToken;

use super::target::{Field, SealError, Sealed, TargetError};

const POLL: Duration = Duration::from_millis(10);

pub(super) struct Pasteboard(());

impl Pasteboard {
    pub(super) fn open() -> Result<Self, TargetError> {
        if !cfg!(target_os = "macos") {
            return Err(TargetError::Spawn(io::Error::new(
                io::ErrorKind::Unsupported,
                "a clipboard run requires macOS",
            )));
        }
        Ok(Self(()))
    }
}

impl Field for Pasteboard {
    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn reset(&mut self) -> Result<(), TargetError> {
        clear();
        Ok(())
    }

    /// Use the driver's write time. The clipboard exposes only the latest copy.
    fn seal(
        &mut self,
        deadline: Instant,
        cancel: &CancelToken,
        received: impl Fn(&str) -> bool,
    ) -> Result<Sealed, SealError> {
        loop {
            let text = read();
            if received(&text) {
                clear();
                return Ok(Sealed {
                    edits: Vec::new(),
                    final_text: text,
                });
            }
            if cancel.is_cancelled() {
                clear();
                return Err(SealError::Target(TargetError::Cancelled));
            }
            if Instant::now() >= deadline {
                clear();
                return Err(SealError::Unreceived);
            }
            std::thread::sleep(POLL);
        }
    }

    fn finish(self) -> Result<(), TargetError> {
        clear();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn read() -> String {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;

    autoreleasepool(|_| {
        NSPasteboard::generalPasteboard()
            .stringForType(&NSString::from_str("public.utf8-plain-text"))
            .map(|text| text.to_string())
            .unwrap_or_default()
    })
}

#[cfg(target_os = "macos")]
fn clear() {
    objc2_app_kit::NSPasteboard::generalPasteboard().clearContents();
}

#[cfg(not(target_os = "macos"))]
fn read() -> String {
    String::new()
}

#[cfg(not(target_os = "macos"))]
fn clear() {}
