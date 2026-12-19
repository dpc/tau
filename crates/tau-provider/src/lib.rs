//! Shared provider management and runtime utilities.
//!
//! This crate exposes small dependency-light helpers shared by provider
//! backends. Streaming providers can use [`StreamRepetitionGuard`] to abort
//! high-confidence tight exact output loops before they become durable
//! assistant output.

pub mod cache_diagnostic;
pub mod credential_codec;
pub mod debug_capture_writer;
pub mod forwarding;
#[doc(hidden)]
pub mod json_span;
pub mod local_summary_compaction;
pub mod outbound_network;
#[doc(hidden)]
pub mod private_attempt_trace;
#[doc(hidden)]
pub mod provider_attempt_timing;
pub mod repetition_guard;
pub mod retry_policy;
pub mod unknown_diagnostics;

pub use outbound_network::{
    OutboundError, OutboundErrorKind, OutboundFailureSource, OutboundNetworkPolicy, OutboundPhase,
    OutboundRouteKind,
};
pub use repetition_guard::{
    RepetitionMode, StreamRepetition, StreamRepetitionGuard, StreamRepetitionKey,
};
