use std::time::Duration;

#[cfg(target_os = "macos")]
use cidre::ns;

/// Whether Low Power Mode is on.
#[cfg(target_os = "macos")]
pub fn is_saving() -> bool {
    ns::ProcessInfo::current().is_low_power_mode_enabled()
}

#[cfg(target_os = "linux")]
pub fn is_saving() -> bool {
    false
}

#[cfg(target_os = "macos")]
#[must_use]
pub fn on_power_mode_change(wake: impl Fn() + Send + Sync + 'static) -> impl Drop {
    ns::NotificationCenter::default().add_observer_guard(
        ns::process_info_notifications::power_state_did_change(),
        None,
        None,
        move |_| wake(),
    )
}

/// How long the machine has slept since it started. Two answers with no sleep
/// in between differ by less than 100 ms.
pub fn time_asleep() -> Duration {
    time_asleep_with(clock::awake, clock::always)
}

/// How long the machine has been awake since it started. This is the host
/// clock, which audio is timed on.
pub fn time_awake() -> Duration {
    clock::awake()
}

/// The most a pause between the clock reads can add to an answer.
const MAX_STALL: Duration = Duration::from_millis(100);

/// The thread can lose its turn between the two clocks, which would look like
/// sleep. The second read of the awake clock shows it, and the pair is read
/// again.
fn time_asleep_with(
    mut awake: impl FnMut() -> Duration,
    mut always: impl FnMut() -> Duration,
) -> Duration {
    loop {
        let before = awake();
        let since_start = always();
        if awake().saturating_sub(before) < MAX_STALL {
            return since_start.saturating_sub(before);
        }
    }
}

#[cfg(target_os = "macos")]
mod clock {
    use std::time::Duration;

    pub(super) fn awake() -> Duration {
        read(libc::CLOCK_UPTIME_RAW)
    }

    pub(super) fn always() -> Duration {
        read(libc::CLOCK_MONOTONIC_RAW)
    }

    #[allow(unsafe_code, reason = "reads a system clock")]
    fn read(clock: libc::clockid_t) -> Duration {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a live timespec. The call fails only for an
        // unknown clock, and both callers pass one macOS has.
        unsafe { libc::clock_gettime(clock, &raw mut time) };
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    }
}

#[cfg(target_os = "linux")]
mod clock {
    use std::time::Duration;

    use rustix::time::{ClockId, clock_gettime};

    pub(super) fn awake() -> Duration {
        read(ClockId::Monotonic)
    }

    pub(super) fn always() -> Duration {
        read(ClockId::Boottime)
    }

    fn read(clock: ClockId) -> Duration {
        let time = clock_gettime(clock);
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const fn seconds(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_power_change_wakes_only_workers_still_listening() {
        let (wake, woken) = std::sync::mpsc::channel();
        let listening = on_power_mode_change(move || wake.send(()).unwrap());
        let center = ns::NotificationCenter::default();
        let change = ns::process_info_notifications::power_state_did_change();
        center.post_with_name_obj(change, None);
        woken.try_recv().unwrap();
        drop(listening);
        center.post_with_name_obj(change, None);
        assert!(woken.try_recv().is_err());
    }

    #[test]
    fn a_stall_between_the_clocks_is_not_sleep() {
        let now = Cell::new(seconds(100));
        let mut stalls = [seconds(5), seconds(2)].into_iter();

        let asleep = time_asleep_with(
            || now.get(),
            || {
                now.set(now.get() + stalls.next().unwrap_or_default());
                now.get() + seconds(60)
            },
        );

        assert_eq!(asleep, seconds(60));
    }
}
