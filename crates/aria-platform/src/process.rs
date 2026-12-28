use std::ffi::{OsStr, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

// <sys/proc_info.h> values libc doesn't carry.
const PROC_UID_ONLY: u32 = 4;
const PROC_PPID_ONLY: u32 = 6;

pub(crate) fn of_user(uid: u32) -> Vec<i32> {
    list(PROC_UID_ONLY, uid)
}

pub(crate) fn children(pid: i32) -> Vec<i32> {
    u32::try_from(pid).map_or_else(|_| Vec::new(), |pid| list(PROC_PPID_ONLY, pid))
}

/// `kind` is one of libproc's kinds of list, and `info` is what that kind
/// lists by.
#[allow(unsafe_code, reason = "libproc fills a caller-owned buffer")]
pub(crate) fn list(kind: u32, info: u32) -> Vec<i32> {
    // SAFETY: a null buffer asks only for the size the list needs.
    let needed = unsafe { libc::proc_listpids(kind, info, std::ptr::null_mut(), 0) };
    let Ok(needed) = usize::try_from(needed) else {
        return Vec::new();
    };
    // Room for processes started between the two calls.
    let mut pids = vec![0i32; needed / size_of::<i32>() + 32];
    let size = c_int::try_from(size_of_val(pids.as_slice())).unwrap_or(c_int::MAX);
    // SAFETY: `pids` is a live buffer of `size` bytes, which the call fills
    // and reports the filled length of.
    let filled = unsafe { libc::proc_listpids(kind, info, pids.as_mut_ptr().cast(), size) };
    let count = usize::try_from(filled).unwrap_or(0) / size_of::<i32>();
    pids.truncate(count.min(pids.len()));
    pids.retain(|&pid| pid > 0);
    pids
}

#[allow(unsafe_code, reason = "libproc fills a caller-owned buffer")]
pub(crate) fn executable(pid: i32) -> Option<PathBuf> {
    const MAX_PATH: usize = libc::PROC_PIDPATHINFO_MAXSIZE as usize;
    let mut path = vec![0u8; MAX_PATH];
    // SAFETY: `path` is a live buffer of `MAX_PATH` bytes; the call writes at
    // most that many and returns the length written.
    let written = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), MAX_PATH as u32) };
    let length = usize::try_from(written).ok().filter(|&length| length > 0)?;
    path.truncate(length);
    Some(PathBuf::from(OsStr::from_bytes(&path)))
}

/// The app macOS holds responsible for `pid`, as Activity Monitor does for a
/// helper that `launchd` started. None when `pid` answers for itself, or on a
/// macOS that can't tell.
#[allow(unsafe_code, reason = "macOS has no public call for this")]
pub(crate) fn responsible_for(pid: i32) -> Option<i32> {
    type Responsible = extern "C" fn(libc::pid_t) -> libc::pid_t;
    static RESPONSIBLE: OnceLock<Option<Responsible>> = OnceLock::new();
    let responsible = RESPONSIBLE.get_or_init(|| {
        // SAFETY: The name is a C string, and the handle asks every loaded
        // library.
        let symbol = unsafe {
            libc::dlsym(
                libc::RTLD_DEFAULT,
                c"responsibility_get_pid_responsible_for_pid".as_ptr(),
            )
        };
        // SAFETY: Aria knows this signature only from what the function does: it
        // takes a process ID and returns another, which is checked below.
        (!symbol.is_null())
            .then(|| unsafe { std::mem::transmute::<*mut libc::c_void, Responsible>(symbol) })
    });
    Some((*responsible)?(pid)).filter(|&host| host > 0 && host != pid)
}
