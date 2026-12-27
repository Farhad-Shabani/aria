use super::{AppAudio, Snapshot, Waker};
use crate::system_audio::Error;

pub(super) fn in_use() -> Result<Vec<AppAudio>, Error> {
    Err(Error::UnsupportedOs)
}

pub(super) fn forget() {}

pub(super) struct Listeners;

impl Listeners {
    pub(super) fn new(_: Waker) -> Self {
        Self
    }

    pub(super) fn look(&mut self) -> Result<Snapshot, Error> {
        Err(Error::UnsupportedOs)
    }

    pub(super) fn stop(&mut self) {}
}
