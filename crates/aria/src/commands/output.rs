//! Command output on stdout. A reader that closes the pipe early, as `head`
//! does, has read enough: later output is dropped, and the command still
//! exits with its own status.

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static CLOSED: AtomicBool = AtomicBool::new(false);

macro_rules! out {
    ($($arg:tt)*) => {
        $crate::commands::output::write(format_args!($($arg)*))
    };
}

macro_rules! outln {
    () => {
        $crate::commands::output::write(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::commands::output::write(format_args!("{}\n", format_args!($($arg)*)))
    };
}

pub(super) fn write(text: fmt::Arguments<'_>) -> io::Result<()> {
    checked(|| io::stdout().lock().write_fmt(text))
}

pub(super) fn flush() -> io::Result<()> {
    checked(|| io::stdout().flush())
}

pub(super) fn closed() -> bool {
    CLOSED.load(Ordering::Relaxed)
}

fn checked(write: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    if closed() {
        return Ok(());
    }
    match write() {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            CLOSED.store(true, Ordering::Relaxed);
            Ok(())
        }
        written => written,
    }
}
