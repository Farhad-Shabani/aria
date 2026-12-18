//! Text-free marks at the boundaries a press and its dictated words cross,
//! for the latency bench to time each stage.
//!
//! Only a build with the `latency-bench` feature emits marks, numbers the
//! words they name, or carries word sources. Any other build keeps just
//! [`TARGET`] and [`EMITTED`] here, and does none of that work.
//!
//! With the feature, library code emits each mark through its emitter here,
//! as a `tracing` debug event on [`TARGET`], and `Mark::from_event` reads
//! the event back. How an event spells its mark is this module's alone, so
//! a reader is built with the marks it reads. A mark never carries text,
//! audio or paths. Without a subscriber that keeps marks, a mark costs one
//! disabled-level check, and work done only for a mark waits on
//! `is_enabled`. Word sources run either way: the decoder numbers every
//! segment, each rewrite checks whether its words still pair one to one
//! with those ordinals, and correction carries them into the
//! [`Sourced`](crate::transcription::layer::Sourced) text it hands out.
//!
//! Words are identified by their ordinal in the operation's finalized words:
//! the decoder numbers them as it finalizes them, and every later stage names
//! the ordinals it carries.

#[cfg(feature = "latency-bench")]
mod emitted;
#[cfg(feature = "latency-bench")]
pub use emitted::*;

pub const TARGET: &str = "aria::marks";

/// Whether this build emits marks.
pub const EMITTED: bool = cfg!(feature = "latency-bench");
