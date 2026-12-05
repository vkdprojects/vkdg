//! Context compression policy for conversation requests.
//! Applied as a `pre_dispatch` hook when configured on a route.
//! Never modifies context without explicit route consent.
//!
//! Everything here is a pure function of the request it is given: no I/O, no clock, no
//! randomness, no knowledge of routing, credentials or configuration.
//!
//! - **RTK** ([`RtkCompressor`]) rewrites individual `ToolResult` blocks, independent of their
//!   position and of the size of the conversation, so a prefix sent earlier is reproduced byte
//!   for byte on later turns.
//! - **Compaction** removes or replaces the oldest whole turns: [`plan_truncation`] /
//!   [`apply_truncation`] drop them, [`plan_summary`] / [`apply_summary`] replace them with a
//!   summary the caller obtains from a model. A tool call and its results are never separated.
//! - **Accounting** ([`classify_result`]) says what a tool result is made of, from a bounded
//!   sample of its text, so an operator can see what their traffic consists of.

pub mod caveman;
pub mod class;
pub mod estimate;
pub mod groups;
mod mark;
pub mod metrics;
mod noise;
pub mod packs;
pub mod registry;
pub mod result_class;
pub mod rtk;
pub mod stacked;
pub mod styles;
pub mod summary;
#[cfg(test)]
mod testkit;
mod tidy;
pub mod truncate;

pub use caveman::CavemanCompressor;
pub use class::ContentClass;
pub use estimate::{estimate_message_tokens, estimate_request_tokens, estimate_text_tokens};
pub use groups::protected_prefix_boundary;
pub use metrics::CompressionMetrics;
pub use registry::PackRegistry;
pub use result_class::{classify_result, ResultClass};
pub use rtk::{RtkCompressor, RtkReport};
pub use stacked::StackedCompressor;
pub use styles::OutputStyle;
pub use summary::{
    apply_summary, apply_summary_in_place, plan_summary, SummaryError, SummaryOptions, SummaryPlan,
    SUMMARIZER_INSTRUCTIONS,
};
pub use truncate::{
    apply_truncation, apply_truncation_in_place, plan_truncation, TruncateCompressor,
    TruncateOptions, TruncatePolicy, TruncateResult, TruncationPlan,
};

use vkdg_operations::ConversationRequest;

/// A filter pack applies targeted text transformations to one `ContentClass`.
///
/// Implement this trait to add a new pack.
/// Register via `PackRegistry`; enable/disable per route.
pub trait FilterPack: Send + Sync {
    /// Unique identifier: `"rtk:<name>"` for built-in, `"custom:<name>"` for user packs.
    fn id(&self) -> &str;

    /// Which `ContentClass` this pack handles.
    fn handles(&self) -> ContentClass;

    /// Apply the filter and return the compressed text.
    ///
    /// Must preserve: code blocks, URLs, file paths, identifiers, numbers.
    /// A pack that removes text should say how much, with `[rtk: N bytes removed]`; `RtkCompressor`
    /// adds that marker when a pack does not.
    fn apply(&self, text: &str) -> String;

    /// One-line description for admin UI and docs.
    fn description(&self) -> &str;

    /// A rough, unmeasured hint (percent) for logging. Not a promise: the real reduction depends
    /// on the text.
    fn estimated_reduction_pct(&self) -> u8;
}

/// Native Rust compressor interface — mirrors the WIT compressor-plugin interface.
/// Native implementations (Caveman, RTK) implement this trait directly.
/// WASM plugins implement the WIT interface; the host adapts via a shim.
pub trait Compressor: Send + Sync {
    fn name(&self) -> &str;

    /// Estimate tokens before compressing (cheap, used for threshold check).
    fn estimate_tokens(&self, req: &ConversationRequest) -> u32;

    /// Compress the request. Returns the modified request + metrics.
    /// Returns Err if this compressor cannot handle this request type.
    fn compress(
        &self,
        req: ConversationRequest,
        budget: u32,
    ) -> Result<(ConversationRequest, CompressionMetrics), CompressionError>;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompressionError {
    /// No legal cut makes the request fit; `required` is the size of the smallest legal result.
    #[error("budget exhausted: required {required}, available {available}")]
    BudgetExhausted { required: u32, available: u32 },
    #[error("not applicable for this request type")]
    NotApplicable,
    /// A stored plan no longer describes the request it was applied to.
    #[error("compaction plan no longer matches the request")]
    PlanMismatch,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum CompressionStrategy {
    /// Drop the oldest whole turns until the estimated size fits `max_tokens`.
    Truncate { max_tokens: u32 },
}

/// Apply the configured compression strategy to a `ConversationRequest`.
/// Returns the (possibly modified) request and metrics about what changed.
///
/// Model-written summaries are not a strategy here: they need a model call, which belongs to
/// the caller. See [`plan_summary`] and [`apply_summary`].
pub fn apply(
    strategy: &CompressionStrategy,
    req: ConversationRequest,
    budget: u32,
) -> Result<(ConversationRequest, CompressionMetrics), CompressionError> {
    let CompressionStrategy::Truncate { max_tokens } = strategy;
    truncate::apply(req, *max_tokens, budget)
}
