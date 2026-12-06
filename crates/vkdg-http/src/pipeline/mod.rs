//! Request pipeline orchestration.
//!
//! Entry point: `run_conversation_pipeline`. The pipeline runs each
//! request through admission, routing, credential fetch, upstream
//! dispatch, and response handling as a sequence of named steps.

pub(crate) mod entry;
pub(crate) mod helpers;
pub(crate) mod inner;
mod model_availability;
pub mod phases;
pub(crate) mod session_affinity;
pub(crate) mod summary;

pub use entry::{run_conversation_pipeline, PendingLog, Replayed};

pub(crate) mod relay;
pub(crate) mod think_tags;
mod tier_hints;
pub mod warmup;
