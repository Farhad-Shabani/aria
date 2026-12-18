//! The `latency-bench` feature tracks word origins even without a tracing
//! subscriber. Marks identify words by position within an operation. They
//! contain no text, audio or paths.

#[cfg(feature = "latency-bench")]
mod emitted;
#[cfg(feature = "latency-bench")]
pub use emitted::*;

pub const TARGET: &str = "aria::marks";

pub const EMITTED: bool = cfg!(feature = "latency-bench");
