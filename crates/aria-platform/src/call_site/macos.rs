use std::time::{Duration, Instant};

use cidre::ax;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::NSString;

use crate::accessibility::{Trust, element};
use crate::app_audio::App;

/// A read takes a few milliseconds, unless the app hangs.
const READ_BUDGET: Duration = Duration::from_millis(500);
/// How soon a permission given during a call is noticed. Each check starts a
/// process.
const CHECK_EVERY: Duration = Duration::from_secs(60);

pub(super) fn main_window_address(app: &App) -> Option<String> {
    // Aria's own answer can miss a new permission, and a lost one only makes the
    // read fail.
    if !Trust::in_process().is_trusted() && !Trust::reuse_within(CHECK_EVERY).is_trusted() {
        return None;
    }
    let app = ax::UiElement::with_app_pid(only_process_of(&app.id)?);
    let deadline = Instant::now() + READ_BUDGET;
    element::limit(&app, deadline).ok()?;
    let window = app.attr_value(ax::attr::main_window()).ok()?;
    let window = element::ui_element(&window)?;
    element::limit(window, deadline).ok()?;
    let address = window.attr_value(ax::attr::document()).ok()?;
    Some(address.try_as_string()?.to_string())
}

/// `None` while the app runs twice, since nothing tells which one has the call.
fn only_process_of(id: &str) -> Option<i32> {
    autoreleasepool(|_| {
        let running =
            NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(id));
        (running.count() == 1).then(|| running.objectAtIndex(0).processIdentifier())
            // An app that quit meanwhile has -1.
            .filter(|&pid| pid > 0)
    })
}
