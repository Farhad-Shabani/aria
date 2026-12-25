use std::cell::OnceCell;
use std::ffi::c_void;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use cidre::{arc, ax, cf, mach};
use objc2::rc::autoreleasepool;

use super::{DictationUndo, UndoState, element};

// Electron can take over 150 ms to register the first observer.
pub(super) const START_BUDGET: Duration = Duration::from_millis(500);

pub(super) struct Watch {
    #[cfg(not(test))]
    port: mach::Port,
    #[cfg(test)]
    port: Option<mach::Port>,
}

// Each `Watch` runs on its own thread, so AX never needs a pointer into Rust.
thread_local! {
    static STATE: OnceCell<Weak<UndoState>> = const { OnceCell::new() };
}

impl Watch {
    fn new(port: mach::Port) -> Self {
        Self {
            #[cfg(not(test))]
            port,
            #[cfg(test)]
            port: Some(port),
        }
    }

    fn port(&self) -> Option<mach::Port> {
        #[cfg(not(test))]
        {
            Some(self.port)
        }
        #[cfg(test)]
        {
            self.port
        }
    }

    pub(super) fn start(process: u32, undo: &DictationUndo) {
        let Ok(pid) = i32::try_from(process) else {
            return undo.discard_for("invalid observer target");
        };
        let deadline = Instant::now() + START_BUDGET;
        let state = Arc::downgrade(&undo.0);
        if thread::Builder::new()
            .name("aria-undo-focus".into())
            .spawn(move || {
                autoreleasepool(|_| {
                    let Some(_observer) = register(pid, state.clone(), deadline) else {
                        if let Some(s) = state.upgrade() {
                            DictationUndo(s).discard_for("focus observer registration failed");
                        }
                        return;
                    };
                    run(|watch| {
                        state
                            .upgrade()
                            .is_some_and(|s| DictationUndo(s).watching(watch))
                    });
                    if let Some(s) = state.upgrade() {
                        DictationUndo(s).discard();
                    }
                });
            })
            .is_err()
        {
            undo.discard_for("focus observer thread failed");
        }
    }

    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self { port: None }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let Some(port) = self.port() else { return };
        // A queued stop survives a drop before the worker enters CFRunLoopRun.
        // The input tap must never wait for the observer to tear down.
        let mut header = mach::MsgEmptySend::with_remote_port(port).header;
        let size = header.size;
        if let Err(error) = mach::msg(
            &mut header,
            mach::MsgOpt::SEND_MSG | mach::MsgOpt::SEND_TIMEOUT,
            size,
            0,
            mach::Port::NULL,
            mach::MsgTimeout(0),
            mach::Port::NULL,
        )
        .result()
        {
            tracing::warn!(?error, "could not stop undo focus observer");
        }
    }
}

pub(super) fn observe(
    pid: i32,
    application: &ax::UiElement,
    callback: ax::ObserverCb,
    notifications: &[&ax::Notification],
    deadline: Instant,
) -> Option<arc::R<ax::Observer>> {
    let mut observer = ax::Observer::with_cb(pid, callback).ok()?;
    for notification in notifications {
        element::limit(application, deadline).ok()?;
        observer
            .add_notification(application, notification, std::ptr::null_mut())
            .ok()?;
    }
    let run_loop = cf::RunLoop::current();
    let mode = cf::RunLoopMode::default();
    run_loop.add_src(observer.run_loop_src(), mode);
    run_loop
        .contains_src(observer.run_loop_src(), mode)
        .then_some(observer)
}

fn register(pid: i32, state: Weak<UndoState>, deadline: Instant) -> Option<arc::R<ax::Observer>> {
    let app = ax::UiElement::with_app_pid(pid);
    STATE.with(|slot| slot.set(state)).ok()?;
    let mut observer = observe(
        pid,
        &app,
        notified,
        &[
            ax::notification::focused_ui_element_changed(),
            ax::notification::app_deactivated(),
        ],
        deadline,
    )?;
    // Synchronous fields still work when the app doesn't publish selection changes.
    element::limit(&app, deadline).ok()?;
    if let Err(error) = observer.add_notification(
        &app,
        ax::notification::selected_text_changed(),
        std::ptr::null_mut(),
    ) {
        tracing::debug!(?error, "no selection notifications for undo");
    }
    if element::limit(&app, deadline).is_ok()
        && let Err(error) = observer.add_notification(
            &app,
            ax::notification::value_changed(),
            std::ptr::null_mut(),
        )
    {
        tracing::debug!(?error, "no formatting notifications for undo");
    }
    Some(observer)
}

fn run(ready: impl FnOnce(Watch) -> bool) {
    let Some(mut port) = cf::MachPort::new(stop) else {
        return;
    };
    if let Some(source) = port.run_loop_src(0) {
        let run_loop = cf::RunLoop::current();
        let mode = cf::RunLoopMode::default();
        run_loop.add_src(&source, mode);
        if run_loop.contains_src(&source, mode) && ready(Watch::new(port.port())) {
            cf::RunLoop::run();
        }
    }
    port.invalidate();
}

extern "C-unwind" fn stop(_: &mut cf::MachPort, _: *mut c_void, _: cf::Index, _: *mut c_void) {
    cf::RunLoop::current().stop();
}

extern "C" fn notified(
    _: &mut ax::Observer,
    element: &mut ax::UiElement,
    notification: &ax::Notification,
    _: *mut c_void,
) {
    STATE.with(|slot| {
        if let Some(state) = slot.get() {
            dispatch(state, element, notification);
        }
    });
}

fn dispatch(state: &Weak<UndoState>, element: &ax::UiElement, notification: &ax::Notification) {
    let Some(state) = state.upgrade() else {
        return;
    };
    let undo = DictationUndo(state);
    if notification == ax::notification::selected_text_changed() {
        undo.selection_changed();
    } else if notification == ax::notification::value_changed() {
        undo.value_changed(element, Instant::now() + super::EDIT_BUDGET);
    } else if notification == ax::notification::app_deactivated() {
        undo.deactivated();
    } else {
        undo.focus_changed(element);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn returning_to_the_original_field_does_not_restore_undo() {
        let undo = super::super::tests::posted();
        let press = Arc::downgrade(&undo.0);
        let changed = ax::notification::focused_ui_element_changed();
        dispatch(&press, &ax::UiElement::with_app_pid(1), changed);
        assert!(!undo.is_discarded());
        dispatch(&press, &ax::UiElement::with_app_pid(2), changed);
        dispatch(&press, &ax::UiElement::with_app_pid(1), changed);
        assert!(undo.is_discarded());
    }

    #[test]
    fn focus_notification_for_the_same_field_during_removal_does_not_abort() {
        let undo = super::super::tests::posted();
        let press = Arc::downgrade(&undo.0);
        let changed = ax::notification::focused_ui_element_changed();
        let _insertion = undo.take().unwrap();
        dispatch(&press, &ax::UiElement::with_app_pid(1), changed);
        assert!(!undo.is_discarded());
        assert!(undo.reserve_edit());
        dispatch(&press, &ax::UiElement::with_app_pid(1), changed);
        assert!(!undo.is_discarded());
        dispatch(&press, &ax::UiElement::with_app_pid(2), changed);
        assert!(undo.is_discarded());
    }

    #[test]
    fn deactivation_alone_spends_the_press() {
        let undo = super::super::tests::posted();
        let press = Arc::downgrade(&undo.0);
        dispatch(
            &press,
            &ax::UiElement::with_app_pid(1),
            ax::notification::app_deactivated(),
        );
        assert!(undo.is_discarded());
    }

    #[test]
    fn dropping_the_watch_releases_an_idle_worker_without_an_ax_event() {
        let (ready, receive) = mpsc::sync_channel(1);
        let (finished, exit) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            run(|watch| ready.send(watch).is_ok());
            finished.send(()).unwrap();
        });
        let timeout = Duration::from_secs(2);
        drop(receive.recv_timeout(timeout).unwrap());
        exit.recv_timeout(timeout).unwrap();
        worker.join().unwrap();
    }
}
