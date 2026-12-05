//! A model nobody serves, told apart from a model nobody can serve right now.
//!
//! Routing says "no connection" for both, and they are different answers. A known model whose
//! connections are cooling, full, unhealthy or capped is only unavailable for a while and keeps
//! the answer that says so: a 429 with the wait, a 402 naming the cap, a 502 until a slot frees.
//! A model that no connection is configured to serve cannot be served later either. That one is a
//! 404, which clients do not retry, instead of a 502, which they do.

use vkdg_core::pipeline::PipelineCtx;
use vkdg_core::VkdgError;

use crate::PipelineState;

/// The 404 for a request whose model no connection is configured to serve, or `None` when the
/// request goes on to routing. Asked before routing, so a missing model costs no routing hints,
/// no replay lookup, no summary and no upstream call.
///
/// `model` is the one that would go upstream: a combo's own model when the request names a
/// combo, so a combo is judged by what it sends and never by its name. The question is the
/// catalog's configuration alone (see [`vkdg_connections::ConnectionCatalog::is_model_unserved`]),
/// so health, cooldown, load and spend caps never make a known model missing. A route whose
/// targets lack a model that another connection lists is not touched: routing still never goes
/// around a route, and keeps its own error for it.
///
/// A pinned connection (the console's "Test" button) names its connection and skips routing, so
/// it may probe a model its account offers that no configuration lists. It skips this too.
pub(super) fn unserved(
    pipeline: &PipelineState,
    ctx: &PipelineCtx,
    model: &str,
) -> Option<VkdgError> {
    if ctx.pinned_connection.is_some() || !pipeline.catalog.is_model_unserved(model) {
        return None;
    }
    let requested = ctx.envelope.model_requested.as_str();
    Some(VkdgError::model_not_found(
        requested,
        (requested != model).then_some(model),
    ))
}

#[cfg(test)]
mod tests;
