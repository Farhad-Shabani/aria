use super::{Error, Heard};

pub(super) enum Tap {}

impl Tap {
    pub(super) fn open(_: impl Fn() -> bool) -> Result<Option<Self>, Error> {
        Err(Error::UnsupportedOs)
    }

    pub(super) fn open_app(_: &str, _: impl Fn() -> bool) -> Result<Option<Self>, Error> {
        Err(Error::UnsupportedOs)
    }

    pub(super) fn sample_rate(&self) -> u32 {
        match *self {}
    }

    pub(super) fn read(&mut self, _: &mut [f32]) -> Result<Option<Heard>, Error> {
        match *self {}
    }

    pub(super) fn stop(&mut self) -> Result<(), Error> {
        match *self {}
    }
}
