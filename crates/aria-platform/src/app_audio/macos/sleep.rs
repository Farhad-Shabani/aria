use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use cidre::{arc, dispatch};

use super::super::Waker;
use super::lock;

type Port = *mut c_void;
type Callback = extern "C" fn(*mut c_void, u32, u32, *mut c_void);

#[allow(unsafe_code, reason = "IOKit's power interface has no safe binding")]
#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IORegisterForSystemPower(
        context: *mut c_void,
        port: *mut Port,
        callback: Callback,
        notifier: *mut u32,
    ) -> u32;
    fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
    fn IOAllowPowerChange(root: u32, change: isize) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IONotificationPortSetDispatchQueue(port: Port, queue: &dispatch::Queue);
    fn IONotificationPortDestroy(port: Port);
}

/// `kIOMessageCanSystemSleep`.
const MAY_SLEEP: u32 = 0xe000_0270;
/// `kIOMessageSystemWillSleep`.
const WILL_SLEEP: u32 = 0xe000_0280;
/// `kIOMessageSystemHasPoweredOn`.
const IS_AWAKE: u32 = 0xe000_0300;

/// Wakes a thread each time the Mac wakes, until this is dropped.
pub(super) struct SleepWatch {
    /// What macOS hands the callback in place of a pointer.
    number: usize,
    port: Port,
    /// Where the callback runs, one call at a time.
    queue: arc::R<dispatch::Queue>,
    notifier: u32,
    root: u32,
}

// SAFETY: The port is only handed to IOKit once more, by the one drop, and
// IOKit lets any thread destroy it. A dispatch queue belongs to no thread.
#[allow(unsafe_code, reason = "a raw pointer is tied to its thread by default")]
unsafe impl Send for SleepWatch {}

/// Whom to wake, and where to answer, for each [`SleepWatch`]. A static, so
/// a callback after its watch was dropped finds nothing. A callback holds the
/// lock until it has answered, so an entry means that its `root` is open.
static WATCHING: Mutex<BTreeMap<usize, Watching>> = Mutex::new(BTreeMap::new());

struct Watching {
    waker: Waker,
    root: u32,
}

impl SleepWatch {
    #[allow(unsafe_code, reason = "IOKit's power interface has no safe binding")]
    pub(super) fn start(waker: Waker) -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut port = ptr::null_mut();
        let mut notifier = 0;
        // SAFETY: `port` and `notifier` are writable for the call. The context
        // is a number that nothing reads as a pointer.
        let root = unsafe {
            IORegisterForSystemPower(
                ptr::without_provenance_mut(number),
                &raw mut port,
                power_changed,
                &raw mut notifier,
            )
        };
        if root == 0 {
            return None;
        }
        lock(&WATCHING).insert(number, Watching { waker, root });
        let queue = dispatch::Queue::new();
        // SAFETY: The registration made `port`, and only the drop below
        // destroys it. The queue lives until after that.
        unsafe { IONotificationPortSetDispatchQueue(port, &queue) };
        Some(Self {
            number,
            port,
            queue,
            notifier,
            root,
        })
    }
}

impl Drop for SleepWatch {
    #[allow(unsafe_code, reason = "IOKit's power interface has no safe binding")]
    fn drop(&mut self) {
        // SAFETY: It comes from the registration, and is let go of once.
        unsafe { IODeregisterForSystemPower(&raw mut self.notifier) };
        // Lets the callbacks that already wait here answer the Mac.
        self.queue.sync_f(ptr::null_mut::<c_void>(), nothing);
        lock(&WATCHING).remove(&self.number);
        // SAFETY: Both come from the same registration, and are let go of
        // once, after it.
        unsafe {
            IONotificationPortDestroy(self.port);
            IOServiceClose(self.root);
        }
    }
}

extern "C-unwind" fn nothing(_: *mut c_void) {}

extern "C" fn power_changed(number: *mut c_void, _service: u32, message: u32, change: *mut c_void) {
    let watching = lock(&WATCHING);
    let Some(Watching { waker, root }) = watching.get(&number.addr()) else {
        return;
    };
    match message {
        // The Mac waits up to 30 s for this answer.
        MAY_SLEEP | WILL_SLEEP => allow(*root, change),
        IS_AWAKE => waker.wake(),
        _ => {}
    }
}

#[allow(unsafe_code, reason = "IOKit's power interface has no safe binding")]
fn allow(root: u32, change: *mut c_void) {
    // SAFETY: It takes two numbers, and refuses ones it doesn't know.
    let refused = unsafe { IOAllowPowerChange(root, change.addr().cast_signed()) };
    if refused != 0 {
        tracing::debug!(refused, "the Mac doesn't wait for this answer to its sleep");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::super::Changes;
    use super::*;

    #[test]
    fn a_wait_ends_as_the_mac_wakes_and_not_as_it_goes_to_sleep() {
        let mut changes = Changes::new();
        let watch = SleepWatch::start(changes.waker()).expect("macOS refused");
        let context = ptr::without_provenance_mut(watch.number);
        let brief = Duration::from_millis(20);
        let mut lasts = |message| {
            power_changed(context, 0, message, ptr::null_mut());
            let asleep = Instant::now();
            changes.wait(Some(brief));
            asleep.elapsed() >= brief
        };

        assert!(lasts(WILL_SLEEP));
        assert!(!lasts(IS_AWAKE));
        drop(watch);
        assert!(lasts(IS_AWAKE), "nobody watches any more");
    }

    #[test]
    fn a_callback_that_runs_ends_before_its_watch_is_gone() {
        static HAS_ENDED: AtomicBool = AtomicBool::new(false);
        extern "C-unwind" fn answer_slowly(_: *mut c_void) {
            thread::sleep(Duration::from_millis(50));
            HAS_ENDED.store(true, Ordering::Relaxed);
        }
        let watch = SleepWatch::start(Waker::default()).expect("macOS refused");
        watch
            .queue
            .async_f(ptr::null_mut::<c_void>(), answer_slowly);
        drop(watch);
        assert!(HAS_ENDED.load(Ordering::Relaxed));
    }

    #[test]
    fn a_watch_that_ends_waits_for_a_callback_that_came_late() {
        let waker = Waker::default();
        let watch = SleepWatch::start(waker.clone()).expect("macOS refused");
        let number = watch.number;
        let held = waker.0.is_woken.lock().unwrap();
        let late = thread::spawn(move || {
            let context = ptr::without_provenance_mut(number);
            power_changed(context, 0, IS_AWAKE, ptr::null_mut());
        });
        thread::sleep(Duration::from_millis(50));
        let ending = thread::spawn(move || drop(watch));
        thread::sleep(Duration::from_millis(50));

        assert!(!ending.is_finished(), "the callback may still answer");
        drop(held);
        late.join().unwrap();
        ending.join().unwrap();
    }
}
