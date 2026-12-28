//! Which apps play sound or use a microphone, never what is heard.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use crate::system_audio;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod unsupported;

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "macos")]
pub use macos::app_ids;
#[cfg(target_os = "macos")]
pub(crate) use macos::processes_of;
#[cfg(not(target_os = "macos"))]
use unsupported as platform;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(5 * 60);

pub const fn is_supported() -> bool {
    cfg!(target_os = "macos")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    /// The bundle identifier, or the executable's name for a program without
    /// one.
    pub id: String,
    pub name: String,
}

/// What one app does with audio now, its helper processes counted with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppAudio {
    pub app: App,
    pub plays: bool,
    pub records: bool,
}

/// Every app that plays sound or uses a microphone now, by id. Aria's own
/// processes are left out.
pub fn in_use() -> Result<Vec<AppAudio>, system_audio::Error> {
    platform::in_use()
}

/// Forgets every app seen so far, and what each one did.
pub fn forget() {
    platform::forget();
}

/// Lets a thread sleep until an app may have started or stopped using audio
/// since the last look, or the Mac wakes.
pub struct Changes {
    waker: Waker,
    listeners: platform::Listeners,
    retry_read: Option<Duration>,
    retry_coverage: Option<Duration>,
}

struct Snapshot {
    apps: Vec<AppAudio>,
    is_complete: bool,
}

/// Ends the wait of a [`Changes`], or the next wait when none is under way.
#[derive(Clone, Default)]
pub struct Waker(Arc<Signal>);

/// Core Audio takes this lock as it reports a change, so it is never held
/// while anything else runs.
#[derive(Default)]
struct Signal {
    is_woken: Mutex<bool>,
    woken: Condvar,
}

impl Changes {
    /// Listens to nothing before the first [`look`](Self::look).
    pub fn new() -> Self {
        let waker = Waker::default();
        Self {
            listeners: platform::Listeners::new(waker.clone()),
            waker,
            retry_read: None,
            retry_coverage: None,
        }
    }

    pub fn waker(&self) -> Waker {
        self.waker.clone()
    }

    /// What [`in_use`] says. A missed read or listener bounds the next wait
    /// even if Core Audio sends no further change.
    pub fn look(&mut self) -> Result<Vec<AppAudio>, system_audio::Error> {
        let looked = self.listeners.look();
        self.after_look(looked)
    }

    fn after_look(
        &mut self,
        looked: Result<Snapshot, system_audio::Error>,
    ) -> Result<Vec<AppAudio>, system_audio::Error> {
        let back_off =
            |last: Option<Duration>| last.map_or(FIRST_RETRY, |wait| (wait * 2).min(LAST_RETRY));
        match looked {
            Ok(snapshot) => {
                self.retry_read = None;
                self.retry_coverage =
                    (!snapshot.is_complete).then(|| back_off(self.retry_coverage));
                Ok(snapshot.apps)
            }
            Err(error) => {
                self.retry_read = Some(back_off(self.retry_read));
                Err(error)
            }
        }
    }

    /// Only a [`Waker`] ends a wait from here to the next look.
    pub fn stop_listening(&mut self) {
        self.listeners.stop();
        self.retry_read = None;
        self.retry_coverage = None;
    }

    fn until_next_look(&self, timeout: Option<Duration>) -> Option<Duration> {
        timeout
            .into_iter()
            .chain(self.retry_read.or(self.retry_coverage))
            .min()
    }

    pub fn wait(&mut self, timeout: Option<Duration>) {
        let timeout = self.until_next_look(timeout);
        let Signal { is_woken, woken } = &*self.waker.0;
        let is_asleep = |is_woken: &mut bool| !*is_woken;
        let guard = is_woken.lock().unwrap_or_else(PoisonError::into_inner);
        let mut is_woken = match timeout {
            None => woken
                .wait_while(guard, is_asleep)
                .unwrap_or_else(PoisonError::into_inner),
            Some(timeout) => {
                woken
                    .wait_timeout_while(guard, timeout, is_asleep)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
        *is_woken = false;
    }
}

impl Default for Changes {
    fn default() -> Self {
        Self::new()
    }
}

impl Waker {
    pub fn wake(&self) {
        let Signal { is_woken, woken } = &*self.0;
        *is_woken.lock().unwrap_or_else(PoisonError::into_inner) = true;
        woken.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_failed_look_is_tried_again_ever_later() {
        let mut changes = Changes::new();
        let failed = |changes: &mut Changes| {
            let looked = changes.after_look(Err(system_audio::Error::UnsupportedOs));
            assert!(looked.is_err());
            changes.until_next_look(None)
        };
        assert_eq!(failed(&mut changes), Some(FIRST_RETRY));
        assert_eq!(failed(&mut changes), Some(FIRST_RETRY * 2));
        for _ in 0..20 {
            failed(&mut changes);
        }
        assert_eq!(failed(&mut changes), Some(LAST_RETRY));

        for _ in 0..12 {
            changes
                .after_look(Ok(Snapshot {
                    apps: Vec::new(),
                    is_complete: false,
                }))
                .unwrap();
        }
        assert_eq!(changes.until_next_look(None), Some(LAST_RETRY));
        assert_eq!(failed(&mut changes), Some(FIRST_RETRY));
        for _ in 0..3 {
            failed(&mut changes);
        }
        let soon = Some(Duration::from_secs(5));
        assert_eq!(changes.until_next_look(soon), soon);
        let healthy = Snapshot {
            apps: Vec::new(),
            is_complete: true,
        };
        changes.after_look(Ok(healthy)).unwrap();
        assert_eq!(changes.until_next_look(None), None);
        assert_eq!(changes.until_next_look(soon), soon);
        assert_eq!(failed(&mut changes), Some(FIRST_RETRY));
        changes.stop_listening();
        assert_eq!(changes.until_next_look(None), None);
        assert_eq!(failed(&mut changes), Some(FIRST_RETRY));
    }

    #[test]
    fn a_wake_ends_one_wait_even_when_it_comes_first() {
        let mut changes = Changes::new();
        let waker = changes.waker();
        waker.wake();
        waker.wake();
        changes.wait(None);

        let brief = Duration::from_millis(20);
        let asleep = Instant::now();
        changes.wait(Some(brief));
        assert!(asleep.elapsed() >= brief, "two wakes ended two waits");

        let waking = thread::spawn(move || {
            thread::sleep(brief);
            waker.wake();
        });
        changes.wait(None);
        waking.join().unwrap();
    }
}
