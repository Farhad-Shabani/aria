use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use aria_kit::primitives::cancel::CancelToken;
use signal_hook::consts::SIGINT;

/// The terminal sends no SIGINT to the child's process group. The parent must forward
/// cancellation.
pub struct Interrupt {
    flags: &'static Flags,
}

struct Flags {
    terminate: Arc<AtomicBool>,
    raised: Arc<AtomicBool>,
}

static FLAGS: OnceLock<Flags> = OnceLock::new();

impl Interrupt {
    pub fn arm() -> io::Result<Self> {
        let flags = match FLAGS.get() {
            Some(flags) => flags,
            None => {
                let flags = Flags {
                    terminate: Arc::new(AtomicBool::new(true)),
                    raised: Arc::new(AtomicBool::new(false)),
                };
                // Register the default action first so an unarmed interrupt exits
                // immediately.
                signal_hook::flag::register_conditional_default(
                    SIGINT,
                    Arc::clone(&flags.terminate),
                )?;
                signal_hook::flag::register(SIGINT, Arc::clone(&flags.raised))?;
                FLAGS.get_or_init(|| flags)
            }
        };
        flags.raised.store(false, Ordering::SeqCst);
        flags.terminate.store(false, Ordering::SeqCst);
        Ok(Self { flags })
    }

    pub fn token(&self) -> CancelToken {
        let raised = Arc::clone(&self.flags.raised);
        CancelToken::from_fn(move || raised.load(Ordering::SeqCst))
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        self.flags.terminate.store(true, Ordering::SeqCst);
    }
}
