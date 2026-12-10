//! Identity supplied by a configured bridge for native retry arbitration.

use serde::{Deserialize, Serialize};

use super::RouteMember;
use crate::{MessageFactId, ObservationId, SessionId};

/// Native identity and equivalence evidence, independent of Tau routing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeOccurrence {
    /// Stable publisher-wide canonical ID also used by the delivered fact.
    /// Use `scoped` when the native protocol only assigns installation-local
    /// IDs.
    pub message_id: MessageFactId,
    /// Bridge-defined hash of the authenticated, stable native namespace.
    pub namespace: [u8; 32],
    /// Bridge-defined hash of immutable native input, including destination.
    pub content: [u8; 32],
}

impl NativeOccurrence {
    /// Define a new publisher-wide reference for a native format whose raw IDs
    /// repeat across namespaces. Existing mappings must keep their original ID.
    pub fn scoped(namespace: [u8; 32], native_id: &str, content: [u8; 32]) -> Self {
        let mut hash = blake3::Hasher::new_derive_key("tau.native-occurrence.scoped-id.v1");
        hash.update(&namespace);
        hash.update(native_id.as_bytes());
        Self {
            namespace,
            content,
            message_id: MessageFactId::new(format!("native:{}", hash.finalize().to_hex())),
        }
    }
}

/// What a source knows about an occurrence when it requests arbitration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationIntent {
    /// An absent canonical or pending entry cannot establish first use.
    #[default]
    PositivesOnly,
    /// The source independently proves no prior submission was possible.
    ProvenFirst,
}

/// Evidence stamped on a canonical create; never a live delivery grant.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeAcceptanceBinding {
    /// Harness-derived fingerprint of the verified resource installation tuple.
    pub installation: [u8; 32],
    /// Session where the selection took place.
    pub session: SessionId,
    /// Original recipient and immutable journal creation.
    pub member: RouteMember,
    /// Authenticated installation namespace from the configured bridge.
    pub namespace: [u8; 32],
    /// Immutable native content fingerprint at selection.
    pub content: [u8; 32],
}

/// Selection context supplied only on a live pin, never on cold confirmation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReconciledOwner {
    /// Current live pin with the assignment selected for this occurrence.
    Selected {
        selection: ObservationId,
        delegation: Option<SelectedDelegation>,
    },
    /// Existing-only verification, without a new live source binding.
    Retained { observation: ObservationId },
}
impl ReconciledOwner {
    /// Return only the correlation needed to accept the frozen report.
    pub fn pin(&self) -> ReconciliationPin {
        match self {
            Self::Selected { selection, .. } => ReconciliationPin::Selected {
                selection: *selection,
            },
            Self::Retained { observation } => ReconciliationPin::Retained {
                observation: *observation,
            },
        }
    }
}

/// Correlation for an arbitrated create or a retained-fact verification.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReconciliationPin {
    /// A volatile selection owned by the issuing connection.
    Selected { selection: ObservationId },
    /// An exact committed occurrence, usable only for existing-only
    /// verification.
    Retained { observation: ObservationId },
}

/// Assignment selected at first admission, for source-scoped native operations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SelectedDelegation {
    /// Ordinary main whose authority the worker would use.
    pub issuer: super::RouteEndpoint,
    /// Original assignment generation, independent of current send authority.
    pub generation: ObservationId,
}
