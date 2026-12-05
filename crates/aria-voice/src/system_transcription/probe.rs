//! Prototype instrumentation for the replay bench. Not for shipping.

use std::sync::Mutex;
use std::time::Instant;

#[allow(dead_code, reason = "prototype")]
pub(crate) enum Probe {
    Shown { index: usize, end: Option<u64>, label: Option<String> },
    Set { index: usize, label: Option<String> },
    Rebuild { micros: u128 },
}

pub(crate) static PROBE: Mutex<Vec<(Instant, Probe)>> = Mutex::new(Vec::new());

pub(crate) fn note(probe: Probe) {
    PROBE.lock().unwrap().push((Instant::now(), probe));
}

pub(crate) fn label(label: Option<&crate::speaker::Label>) -> Option<String> {
    label.map(|label| format!("{label:?}"))
}
