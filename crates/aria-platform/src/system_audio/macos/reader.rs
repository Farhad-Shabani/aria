use std::mem::ManuallyDrop;

use cidre::{arc, cat, core_audio as ca, os};

/// An aggregate device that reads a tap, and both go with it. cidre's own
/// guards panic in a debug build when Core Audio refuses to let go of them, as
/// it does once a device is gone.
pub struct TapReader {
    pub(super) device: ca::Device,
    tap: ca::Obj,
    callback: Option<ca::DeviceIoProcId>,
    is_running: bool,
}

impl TapReader {
    pub fn new(device: ca::AggregateDevice, tap: ca::TapGuard) -> Self {
        Self {
            device: **ManuallyDrop::new(device),
            tap: ***ManuallyDrop::new(tap),
            callback: None,
            is_running: false,
        }
    }

    /// Without a `callback`, the device only runs.
    #[allow(unsafe_code, reason = "cidre ties a start to a guard of its own")]
    pub fn start(&mut self, callback: Option<ca::DeviceIoProcId>) -> os::Result {
        // SAFETY: It takes two IDs, and refuses ones it doesn't know.
        unsafe { AudioDeviceStart(self.device.0.0, callback) }.result()?;
        self.callback = callback;
        self.is_running = true;
        Ok(())
    }

    #[allow(unsafe_code, reason = "cidre ties a stop to a guard of its own")]
    pub(super) fn stop(&mut self) -> os::Result {
        if !std::mem::take(&mut self.is_running) {
            return Ok(());
        }
        // SAFETY: It takes two IDs, and refuses ones it doesn't know.
        unsafe { AudioDeviceStop(self.device.0.0, self.callback) }.result()
    }

    pub(super) fn format(&self) -> os::Result<cat::AudioStreamBasicDesc> {
        self.tap.prop(&ca::PropSelector::TAP_FORMAT.global_addr())
    }

    pub(super) fn description(&self) -> os::Result<arc::R<ca::TapDesc>> {
        self.tap
            .cf_prop(&ca::PropSelector::TAP_DESCRIPTION.global_addr())
    }

    pub(super) fn describe(&mut self, description: &arc::R<ca::TapDesc>) -> os::Result {
        let address = ca::PropSelector::TAP_DESCRIPTION.global_addr();
        self.tap.set_prop(&address, description)
    }
}

impl Drop for TapReader {
    #[allow(unsafe_code, reason = "cidre's own drops panic on a refusal")]
    fn drop(&mut self) {
        let stopped = self.stop();
        // SAFETY: Each takes one ID, which this owns and lets go of once. The
        // device goes before the tap it reads.
        let (device, tap) = unsafe {
            (
                AudioHardwareDestroyAggregateDevice(self.device.0.0).result(),
                AudioHardwareDestroyProcessTap(self.tap.0).result(),
            )
        };
        for (part, result) in [("stop", stopped), ("device", device), ("tap", tap)] {
            if let Err(error) = result {
                tracing::warn!(%error, part, "Core Audio didn't let go of a tap");
            }
        }
    }
}

#[allow(unsafe_code, reason = "declares Core Audio functions")]
unsafe extern "C" {
    fn AudioDeviceStart(device: u32, callback: Option<ca::DeviceIoProcId>) -> os::Status;
    fn AudioDeviceStop(device: u32, callback: Option<ca::DeviceIoProcId>) -> os::Status;
    fn AudioHardwareDestroyAggregateDevice(device: u32) -> os::Status;
    fn AudioHardwareDestroyProcessTap(tap: u32) -> os::Status;
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Core Audio never gives this number to anything.
    const GONE: ca::Obj = ca::Obj(u32::MAX);

    impl TapReader {
        pub(in super::super) fn of_a_gone_device() -> Self {
            Self {
                device: ca::Device(GONE),
                tap: GONE,
                callback: None,
                is_running: true,
            }
        }
    }

    #[test]
    fn a_device_that_is_gone_is_let_go_of_without_a_panic() {
        let mut reader = TapReader::of_a_gone_device();
        assert!(reader.stop().is_err());
        drop(reader);

        drop(TapReader::of_a_gone_device());
    }
}
