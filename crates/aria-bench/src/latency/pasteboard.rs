use std::time::Instant;

use aria_kit::primitives::cancel::CancelToken;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSPasteboard;
use objc2_foundation::NSString;

use super::target::{Field, SealError, Sealed, TargetError, wait_for_receipt};

const PLAIN_TEXT: &str = "public.utf8-plain-text";

pub(super) struct Pasteboard {
    board: Retained<NSPasteboard>,
    pending: bool,
}

impl Pasteboard {
    pub(super) fn open() -> Self {
        Self {
            board: NSPasteboard::generalPasteboard(),
            pending: false,
        }
    }

    fn clear(&mut self) {
        self.board.clearContents();
        self.pending = false;
    }
}

impl Drop for Pasteboard {
    fn drop(&mut self) {
        // A driver can stop after copying but before it reports the copy.
        if self.pending {
            self.clear();
        }
    }
}

impl Field for Pasteboard {
    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn reset(&mut self) -> Result<(), TargetError> {
        self.board.clearContents();
        self.pending = true;
        Ok(())
    }

    /// Use the driver's write time. The clipboard exposes only the latest copy.
    fn seal(
        &mut self,
        deadline: Instant,
        cancel: &CancelToken,
        received: impl Fn(&str) -> bool,
    ) -> Result<Sealed, SealError> {
        let sealed = wait_for_receipt(deadline, cancel, received, || {
            let final_text = autoreleasepool(|_| {
                self.board
                    .stringForType(&NSString::from_str(PLAIN_TEXT))
                    .map(|text| text.to_string())
                    .unwrap_or_default()
            });
            Ok(Sealed {
                edits: Vec::new(),
                final_text,
            })
        });
        self.clear();
        sealed
    }

    fn finish(self) -> Result<(), TargetError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    // Even uniquely named boards share AppKit's type conversion cache.
    static PASTEBOARD: Mutex<()> = Mutex::new(());

    fn copied() -> Pasteboard {
        let mut field = Pasteboard {
            board: NSPasteboard::pasteboardWithUniqueName(),
            pending: false,
        };
        field.reset().unwrap();
        assert!(field.board.setString_forType(
            &NSString::from_str("trial"),
            &NSString::from_str(PLAIN_TEXT)
        ));
        field
    }

    #[test]
    fn stopping_before_the_driver_reports_its_copy_clears_the_trial() {
        let _guard = PASTEBOARD.lock().unwrap();
        let field = copied();
        let board = field.board.clone();
        drop(field);
        assert!(
            board
                .stringForType(&NSString::from_str(PLAIN_TEXT))
                .is_none()
        );
    }

    #[test]
    fn an_expired_copy_is_rejected_and_cleared() {
        let _guard = PASTEBOARD.lock().unwrap();
        let mut field = copied();
        let result = field.seal(Instant::now(), &CancelToken::never(), |text| {
            text == "trial"
        });
        assert!(matches!(result, Err(SealError::Unreceived)), "{result:?}");
        assert!(
            field
                .board
                .stringForType(&NSString::from_str(PLAIN_TEXT))
                .is_none()
        );
    }

    #[test]
    fn finishing_a_sealed_trial_leaves_later_copies_alone() {
        let _guard = PASTEBOARD.lock().unwrap();
        let mut field = copied();
        let board = field.board.clone();
        let kind = NSString::from_str(PLAIN_TEXT);
        field
            .seal(
                Instant::now() + Duration::from_secs(5),
                &CancelToken::never(),
                |text| text == "trial",
            )
            .unwrap();
        assert!(board.stringForType(&kind).is_none());
        assert!(board.setString_forType(&NSString::from_str("next"), &kind));
        field.finish().unwrap();
        assert_eq!(board.stringForType(&kind).unwrap().to_string(), "next");
    }
}
