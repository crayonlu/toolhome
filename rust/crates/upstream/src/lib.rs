//! Upstream connections: pooled rmcp clients per server, plus capability
//! discovery.
//!
//! Connections are pooled per (server, client-capability profile) and rebuilt
//! when the server record changes (`updatedAt`), which is the same
//! invalidation the TypeScript manager uses. Every slot carries a bridge that
//! forwards server→client requests (sampling, roots, elicitation, extensions)
//! and notifications to the live downstream session.

mod bridge;
mod credentials;
mod manager;
pub mod oauth;

pub use bridge::{
    BridgeContext, EndpointScope, LegacyRound, LegacyRoundOutcome, SlotBridge, UpstreamReply,
    legacy_round_id, take_mrtr_fields, with_mrtr_retry,
};
pub use credentials::{ResolvedCredential, resolve_credential};
pub use manager::{
    UpstreamError, UpstreamEvent, UpstreamManager, UpstreamRequest, is_host_hosted,
    missing_snapshot, page_params, protocol_mode, start_event_dispatcher,
};
