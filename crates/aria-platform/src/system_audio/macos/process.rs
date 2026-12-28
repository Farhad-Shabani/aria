use cidre::{arc, cf, core_audio as ca, ns, os};

use super::{Error, failure, native_error};
use crate::process::children;

/// A program that opened audio, known by Core Audio's own ID for it. It can
/// quit at any time, and each answer is then `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process(u32);

impl Process {
    /// `ca::System::processes` keeps the length it sized before reading, so a
    /// process that quits in between would leave its last entries unwritten.
    #[allow(
        unsafe_code,
        reason = "reads CoreAudio's process list with the size it reports back"
    )]
    pub fn list() -> Result<Vec<Self>, Error> {
        let address = ca::PropSelector::HW_PROCESS_OBJ_LIST.global_addr();
        let system = ca::System::OBJ;
        let mut size = system
            .prop_size(&address)
            .map_err(|error| native_error("list processes", error))?;
        let mut objects = vec![0_u32; size as usize / size_of::<u32>()];
        size = size_of_val(objects.as_slice()) as u32;
        // SAFETY: `objects` owns `size` writable bytes. Core Audio writes at most that
        // many and stores in `size` how many it wrote.
        unsafe {
            AudioObjectGetPropertyData(
                *system,
                &address,
                0,
                std::ptr::null(),
                &mut size,
                objects.as_mut_ptr().cast(),
            )
        }
        .result()
        .map_err(|error| native_error("list processes", error))?;
        objects.truncate(size as usize / size_of::<u32>());
        Ok(objects.into_iter().map(Self).collect())
    }

    pub fn object(self) -> u32 {
        self.0
    }

    pub fn records(self) -> Result<Option<bool>, Error> {
        unless_quit("read microphone use", self.native().is_running_input())
    }

    /// False when it neither plays nor records, in one read instead of two.
    pub(crate) fn is_running(self) -> Result<Option<bool>, Error> {
        unless_quit("read audio use", self.native().is_running())
    }

    pub(crate) fn plays(self) -> Result<Option<bool>, Error> {
        unless_quit("read sound use", self.native().is_running_output())
    }

    pub(crate) fn pid(self) -> Result<Option<i32>, Error> {
        unless_quit("read a process ID", self.native().pid())
    }

    /// Empty for a program that has none.
    pub(crate) fn bundle_id(self) -> Result<Option<String>, Error> {
        let id = self
            .native()
            .prop::<Option<arc::R<cf::String>>>(&ca::PropSelector::PROCESS_BUNDLE_ID.global_addr());
        let id = unless_quit("read a bundle ID", id)?;
        Ok(id.map(|id| id.map_or_else(String::new, |id| id.to_string())))
    }

    fn native(self) -> ca::Process {
        ca::Process(ca::Obj(self.0))
    }
}

#[allow(unsafe_code, reason = "declares a CoreAudio function")]
unsafe extern "C" {
    fn AudioObjectGetPropertyData(
        object: ca::Obj,
        address: *const ca::PropAddr,
        qualifier_size: u32,
        qualifier: *const std::ffi::c_void,
        size: *mut u32,
        data: *mut std::ffi::c_void,
    ) -> os::Status;
}

fn unless_quit<T>(operation: &'static str, answer: os::Result<T>) -> Result<Option<T>, Error> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(error) if error == ca::hardware_err::BAD_OBJ => Ok(None),
        Err(error) => Err(native_error(operation, error)),
    }
}

/// This process and the programs it runs: the system voice and the chat chime
/// play from programs of their own.
pub(crate) struct OwnPids {
    this: i32,
    children: Vec<i32>,
}

impl OwnPids {
    pub(crate) fn current() -> Self {
        let this = ns::ProcessInfo::current().process_id();
        Self {
            this,
            children: children(this),
        }
    }

    pub(crate) fn contains(&self, pid: i32) -> bool {
        pid == self.this || self.children.contains(&pid)
    }
}

/// Core Audio's IDs for this process, the programs it runs, and the Mac app.
pub(super) fn own_processes() -> Result<Vec<u32>, Error> {
    let own = OwnPids::current();
    let this = audio_process(own.this)?.ok_or_else(|| failure("find this process"))?;
    let mut objects = vec![this];
    for &child in &own.children {
        objects.extend(audio_process(child)?);
    }
    objects.extend(
        Process::list()?
            .into_iter()
            .filter(|process| {
                matches!(process.bundle_id(), Ok(Some(id)) if id == crate::MAC_APP_BUNDLE_ID)
            })
            .map(Process::object),
    );
    objects.sort_unstable();
    objects.dedup();
    Ok(objects)
}

fn audio_process(pid: libc::pid_t) -> Result<Option<u32>, Error> {
    let process =
        ca::Process::with_pid(pid).map_err(|error| native_error("find a process", error))?;
    Ok((process.0 != ca::Obj::UNKNOWN).then_some(process.0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_that_quit_has_no_answer_and_other_failures_are_errors() {
        let quit = unless_quit("read", Err::<bool, _>(ca::hardware_err::BAD_OBJ));
        assert!(matches!(quit, Ok(None)));

        let failed = unless_quit("read", Err::<bool, _>(ca::hardware_err::UNKNOWN_PROP));
        assert!(failed.is_err());
    }
}
