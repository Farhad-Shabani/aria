use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use cidre::{arc, ax, cf};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_core_graphics::{CGEventSource, CGEventSourceStateID, CGEventType};

use super::watch::{self, START_BUDGET};
use super::{
    EDIT_BUDGET, Insertion, RESTORE_BUDGET, SELECTION_IGNORED, element, field_focus,
    single_selection,
};

// VS Code can redraw its selection after the window regains focus.
const REFOCUS_SETTLE: Duration = SELECTION_IGNORED.saturating_add(Duration::from_millis(100));
// An app that quits sends no notification.
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
const SLICE: Duration = Duration::from_millis(250);
const GIVE_UP: Duration = Duration::from_secs(60 * 60);

/// Dropping this handle stops and joins the worker.
#[derive(Debug)]
pub struct Deselect {
    stop: CancelToken,
    pending: Arc<Mutex<Option<Vec<LeftSelection>>>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Deselect {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("the undo selection wait panicked");
        }
    }
}

#[derive(Debug)]
pub(super) struct LeftSelection {
    process: u32,
    field: arc::R<ax::UiElement>,
    range: cf::Range,
}

struct Waiting {
    left: LeftSelection,
    application: arc::R<ax::UiElement>,
    observer: arc::R<ax::Observer>,
    expires: Instant,
    input: Option<[u32; 2]>,
}

#[derive(Debug, PartialEq)]
enum Progress {
    Done,
    Away,
    Busy,
}

impl LeftSelection {
    pub(super) fn new(insertion: &Insertion) -> Self {
        Self {
            process: insertion.process,
            field: insertion.field.retained(),
            range: insertion.range,
        }
    }

    pub(super) fn schedule<G>(
        self,
        worker: &mut Option<Deselect>,
        admit: impl Fn() -> Option<G> + Send + 'static,
    ) {
        if let Some(active) = worker
            && let Some(queue) = active
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
        {
            queue.push(self);
            return;
        }
        let pending = Arc::new(Mutex::new(Some(vec![self])));
        let queue = Arc::clone(&pending);
        let stop = CancelToken::new();
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("aria-undo-deselect".into())
            .spawn(move || autoreleasepool(|_| run(&queue, &stopped, admit)));
        match thread {
            Ok(thread) => {
                *worker = Some(Deselect {
                    stop,
                    pending,
                    thread: Some(thread),
                });
            }
            Err(error) => tracing::warn!(%error, "could not wait to clear the undo selection"),
        }
    }
}

fn run<G>(
    pending: &Mutex<Option<Vec<LeftSelection>>>,
    stop: &CancelToken,
    admit: impl Fn() -> Option<G>,
) {
    let mut waiting: Vec<Waiting> = Vec::new();
    while !stop.is_cancelled() {
        let incoming = {
            let mut queue = pending.lock().unwrap_or_else(|e| e.into_inner());
            let requests = queue.as_mut().unwrap();
            // Close admission atomically with the last empty check.
            if waiting.is_empty() && requests.is_empty() {
                *queue = None;
                return;
            }
            std::mem::take(requests)
        };
        for left in incoming {
            if stop.is_cancelled() {
                return;
            }
            waiting.retain(|w| !w.left.field.equal(&left.field));
            if let Some(next) = Waiting::observe(left) {
                waiting.push(next);
            } else {
                tracing::debug!("no focus notifications to clear the undo selection");
            }
        }
        let mut wait = CHECK_INTERVAL;
        waiting.retain_mut(|w| match w.check(stop, &admit) {
            Progress::Done => false,
            Progress::Away => true,
            Progress::Busy => {
                wait = SLICE;
                true
            }
        });
        if !waiting.is_empty() {
            await_notification(stop, wait, || {
                pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|q| !q.is_empty())
            });
        }
    }
}

impl Waiting {
    fn observe(left: LeftSelection) -> Option<Self> {
        let pid = i32::try_from(left.process).ok()?;
        let application = ax::UiElement::with_app_pid(pid);
        let deadline = Instant::now() + START_BUDGET;
        let mut observer = watch::observe(
            pid,
            &application,
            woken,
            &[
                ax::notification::app_activated(),
                ax::notification::focused_ui_element_changed(),
            ],
            deadline,
        )?;
        element::limit(&left.field, deadline).ok()?;
        observer
            .add_notification(
                &left.field,
                ax::notification::value_changed(),
                std::ptr::null_mut(),
            )
            .ok()?;
        Some(Self {
            left,
            application,
            observer,
            expires: Instant::now() + GIVE_UP,
            input: None,
        })
    }

    fn check<G>(&mut self, stop: &CancelToken, admit: impl Fn() -> Option<G>) -> Progress {
        let process = self.left.process;
        let range = self.left.range;
        let watching = || {
            cf::RunLoop::current()
                .contains_src(self.observer.run_loop_src(), cf::RunLoopMode::default())
        };
        if stop.is_cancelled()
            || Instant::now() >= self.expires
            || !watching()
            || !is_running(process as i32)
        {
            return Progress::Done;
        }
        if super::super::frontmost_process().ok() != Some(process) {
            return Progress::Away;
        }
        let input = self.input.unwrap_or_else(input_counts);
        let focused = |field: &ax::UiElement| {
            !stop.is_cancelled()
                && field_focus(
                    &self.application,
                    field,
                    process,
                    Instant::now() + EDIT_BUDGET,
                ) == Some(true)
        };
        collapse_if_refocused(
            &mut *self.left.field,
            focused,
            || {
                self.input.get_or_insert(input);
                let _ = cf::RunLoop::run_in_mode(
                    cf::RunLoopMode::default(),
                    REFOCUS_SETTLE.as_secs_f64(),
                    false,
                );
            },
            admit,
            |field| single_selection(field, range, Instant::now() + RESTORE_BUDGET),
            |field| !watching() || input != input_counts() || collapse(field, range),
        )
    }
}

fn input_counts() -> [u32; 2] {
    [CGEventType::KeyDown, CGEventType::LeftMouseDown].map(|event| {
        CGEventSource::counter_for_event_type(CGEventSourceStateID::CombinedSessionState, event)
    })
}

fn await_notification(stop: &CancelToken, up_to: Duration, pending: impl Fn() -> bool) {
    let until = Instant::now() + up_to;
    while !stop.is_cancelled() && !pending() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let slice = left.min(SLICE).as_secs_f64();
        match cf::RunLoop::run_in_mode(cf::RunLoopMode::default(), slice, true) {
            cf::RunLoopRunResult::TimedOut => {}
            // Without a source it returns at once.
            cf::RunLoopRunResult::Finished => thread::sleep(left.min(SLICE)),
            cf::RunLoopRunResult::HandledSource | cf::RunLoopRunResult::Stopped => return,
        }
    }
}

// An unreadable selection doesn't prove the person changed it.
fn collapse_if_refocused<F, G>(
    field: &mut F,
    focused: impl Fn(&F) -> bool,
    settle: impl FnOnce(),
    admit: impl FnOnce() -> Option<G>,
    selected: impl Fn(&F) -> Option<bool>,
    collapse: impl FnOnce(&mut F) -> bool,
) -> Progress {
    if !focused(field) {
        return Progress::Away;
    }
    settle();
    match selected(field) {
        Some(true) => {}
        Some(false) if focused(field) => return Progress::Done,
        Some(false) | None => return Progress::Away,
    }
    let Some(_guard) = admit() else {
        return Progress::Busy;
    };
    let Some(ours) = selected(field) else {
        return Progress::Away;
    };
    if !focused(field) {
        Progress::Away
    } else if !ours || collapse(field) {
        Progress::Done
    } else {
        Progress::Busy
    }
}

fn collapse(field: &mut ax::UiElement, range: cf::Range) -> bool {
    let caret = cf::Range {
        loc: range.loc + range.len,
        len: 0,
    };
    let until = Instant::now() + EDIT_BUDGET;
    element::limit(field, until).is_ok()
        && field
            .set_attr(
                ax::attr::selected_text_range(),
                &ax::Value::with_cf_range(&caret),
            )
            .is_ok()
        && element::selection(field, until) == Ok(caret)
}

fn is_running(pid: i32) -> bool {
    autoreleasepool(|_| {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid).is_some()
    })
}

extern "C" fn woken(
    observer: &mut ax::Observer,
    _: &mut ax::UiElement,
    notification: &ax::Notification,
    _: *mut c_void,
) {
    // Offsets no longer identify the selection once the field has changed.
    if notification == ax::notification::value_changed() {
        cf::RunLoop::current().remove_src(observer.run_loop_src(), cf::RunLoopMode::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cleanup_requires_unchanged_selection_focus_and_exclusive_delivery() {
        use Progress::{Away, Busy, Done};
        let here = [true, true];
        for (ours, focus, admitted, expected) in [
            (Some(true), here, true, (Done, true)),
            (Some(false), here, true, (Done, false)),
            (None, here, true, (Away, false)),
            (Some(true), here, false, (Busy, false)),
            (Some(true), [false, false], true, (Away, false)),
            (Some(true), [true, false], true, (Away, false)),
            (Some(false), [true, false], true, (Away, false)),
        ] {
            let mut collapsed = false;
            let first = Cell::new(true);
            let result = collapse_if_refocused(
                &mut collapsed,
                |_| {
                    if first.replace(false) {
                        focus[0]
                    } else {
                        focus[1]
                    }
                },
                || {},
                || admitted.then_some(()),
                |_| ours,
                |written| {
                    *written = true;
                    true
                },
            );
            assert_eq!((result, collapsed), expected);
        }
    }

    #[test]
    fn an_ignored_caret_write_leaves_cleanup_pending() {
        assert_eq!(
            collapse_if_refocused(
                &mut (),
                |_| true,
                || {},
                || Some(()),
                |_| Some(true),
                |_| false
            ),
            Progress::Busy
        );
    }

    #[test]
    fn dropping_the_handle_ends_a_long_wait() {
        let stop = CancelToken::new();
        let stopped = stop.clone();
        let (ended, exit) = std::sync::mpsc::channel();
        let thread = thread::spawn(move || {
            await_notification(&stopped, GIVE_UP, || false);
            ended.send(()).unwrap();
        });
        drop(Deselect {
            stop,
            pending: Arc::default(),
            thread: Some(thread),
        });
        assert_eq!(exit.try_recv(), Ok(()));
    }
}
