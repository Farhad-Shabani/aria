//! A thread's claim on the CPU against the rest of the process.
//!
//! An audio callback fills a bounded ring from a realtime thread. At the
//! default class, a saturated CPU leaves the thread draining it unscheduled
//! for longer than the ring holds. On Apple platforms, background work runs
//! below the default class, so it yields the CPU to that thread and to a
//! decode.

/// Lifts the calling thread to the user-interactive class. Failure is
/// logged, not returned: a quiet machine keeps up anyway.
#[cfg(target_vendor = "apple")]
pub fn raise_scheduling_class() {
    if let Err(error) = set_qos_class(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE) {
        tracing::warn!(%error, "could not raise the thread's scheduling class");
    }
}

/// This platform has no unprivileged way to lift a thread.
#[cfg(not(target_vendor = "apple"))]
pub fn raise_scheduling_class() {}

/// Drops the calling thread to the utility class. Failure is logged, not
/// returned: the work still runs, only at the default class.
#[cfg(target_vendor = "apple")]
pub fn lower_scheduling_class() {
    if let Err(error) = set_qos_class(libc::qos_class_t::QOS_CLASS_UTILITY) {
        tracing::warn!(%error, "could not lower the thread's scheduling class");
    }
}

/// Does nothing, since no Linux class is measured to fit background work.
#[cfg(not(target_vendor = "apple"))]
pub fn lower_scheduling_class() {}

/// A QoS band, not a time-constraint policy: a raised thread may also run
/// inference and disk writes, which a realtime budget would punish.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code, reason = "pthread QoS has no safe binding")]
fn set_qos_class(class: libc::qos_class_t) -> std::io::Result<()> {
    /// Relative priority runs from 0 (top of band) down to
    /// `QOS_MIN_RELATIVE_PRIORITY` (-15).
    const TOP_OF_BAND: libc::c_int = 0;

    // SAFETY: the call takes its arguments by value and changes only the
    // calling thread's QoS.
    let errno = unsafe { libc::pthread_set_qos_class_self_np(class, TOP_OF_BAND) };
    if errno == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(errno))
    }
}

#[cfg(all(test, target_vendor = "apple"))]
mod tests {
    use libc::qos_class_t::{QOS_CLASS_UNSPECIFIED, QOS_CLASS_USER_INTERACTIVE, QOS_CLASS_UTILITY};

    use super::*;

    #[allow(unsafe_code, reason = "reading the QoS back has no safe binding")]
    fn current_class() -> u32 {
        let mut class = QOS_CLASS_UNSPECIFIED;
        let mut relative_priority = 0;
        // SAFETY: the out-pointers address locals that outlive the call, and
        // the thread reports the class it last set, a `qos_class_t` variant.
        let errno = unsafe {
            libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut relative_priority)
        };
        assert_eq!(errno, 0);
        class as u32
    }

    #[test]
    fn sets_the_calling_thread_to_user_interactive() {
        std::thread::spawn(|| {
            raise_scheduling_class();
            assert_eq!(current_class(), QOS_CLASS_USER_INTERACTIVE as u32);
        })
        .join()
        .expect("thread panicked");
    }

    #[test]
    fn sets_the_calling_thread_to_utility() {
        std::thread::spawn(|| {
            lower_scheduling_class();
            assert_eq!(current_class(), QOS_CLASS_UTILITY as u32);
        })
        .join()
        .expect("thread panicked");
    }
}
