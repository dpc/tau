//! Transient source-owned discovery. Never downgrade owner slots to path reads.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::{
    AgentId, AgentInitializationId, ContextVisibility, DiscoveryFrontmatterDiagnostic,
    ObservationId, SessionId, SkillName,
};

/// Whether this peer understands owner-bound catalogs and directed reads.
pub fn supported_by(version: Option<crate::ProtocolVersion>) -> bool {
    version.is_some_and(|version| version.major == 29 && version.minor >= 1)
}

/// Byte budget before UTF-8 decoding, shared by sampling and live reads.
pub const MAX_SKILL_CONTENT_BYTES: usize = 64 * 1024;
/// Encoded declaration budget, leaving room for its outer transport envelope.
pub const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;

/// Fresh identity of one scan, including rescans of unchanged inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CatalogId(pub ObservationId);

/// Position in a single catalog, not a path or a global skill identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntryId(pub u64);

/// Context for installing a catalog from the authenticated producer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogTarget {
    /// Baseline used during session discovery.
    Session { session_id: SessionId },
    /// One initialization or its correlated replacement scan.
    Agent {
        session_id: SessionId,
        agent_id: AgentId,
        agent_initialization_id: AgentInitializationId,
        /// Source-local key for project workdir changes; absent for static
        /// guides.
        workdir_key: Option<crate::AgentMetadataKey>,
        refresh_id: Option<u64>,
    },
}

/// Directed installation result. Failure is not an empty replacement.
pub type CatalogReport = Result<SkillCatalog, CatalogFailure>;

/// A failed scan carries its original initialization/refresh binding but no
/// partial inventory or read authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFailure {
    pub target: CatalogTarget,
    pub reason: CatalogFailureReason,
}

/// Source failures leave hard/soft refresh policy to the harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogFailureReason {
    /// The owner could not establish the scan's filesystem context.
    SourceUnavailable,
    /// The complete encoded inventory cannot fit; do not install a subset.
    OverBudget,
    /// The source contains metadata the wire codec cannot represent.
    Unencodable,
}

/// Complete source-local replacement. There is no extension-selected user
/// scope; all file data in this declaration has tool-data authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCatalog {
    /// Fresh key bound to this target on this producer connection only.
    pub id: CatalogId,
    /// Installation scope and refresh correlation.
    pub target: CatalogTarget,
    /// All candidates in traversal order, including losers.
    pub skills: Vec<CatalogSkill>,
    /// Instruction text captured on the producer, in discovery order.
    pub instructions: Vec<CatalogInstruction>,
    /// Parser alerts, including files which produced no candidate.
    pub frontmatter_diagnostics: Vec<DiscoveryFrontmatterDiagnostic>,
}

impl SkillCatalog {
    /// Measure the complete transmitted result, including all instruction
    /// text, parser warnings and paths, without allocating another copy.
    pub fn check_size(&self) -> Result<(), CatalogFailureReason> {
        let report = Result::<_, &CatalogFailure>::Ok(self);
        let bytes = crate::MessageWriter::new(std::io::sink())
            .write_message_with_size(&report)
            .map_err(|_| CatalogFailureReason::Unencodable)?;
        if bytes.get() > MAX_CATALOG_BYTES {
            return Err(CatalogFailureReason::OverBudget);
        }
        Ok(())
    }
}

/// Captured instructions, never reopened by a recipient.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogInstruction {
    /// Canonical reference meaningful only within the owner's namespace.
    pub reference_path: PathBuf,
    /// Original discovery spelling for UI display.
    pub display_path: PathBuf,
    /// Bounded instruction text.
    pub content: String,
}

/// One file's frozen metadata; only `entry` in its catalog permits a read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSkill {
    pub entry: EntryId,
    /// Owner-side reference for display, diagnostics and relative links.
    pub reference_path: PathBuf,
    pub name: SkillName,
    pub description: String,
    pub visibility: ContextVisibility,
    pub add_to_prompt: bool,
    pub user_invocable: bool,
    pub disable_model_invocation: bool,
    pub argument_hint: Option<String>,
    /// Full timestamp precision is needed when resolving cross-root ties.
    #[serde(with = "sampled_time")]
    pub modified: Option<SystemTime>,
    /// Considered only when both competing roots specify a precedence.
    pub source_precedence: Option<u32>,
    /// Discovery observation, not a promise about future live bytes.
    pub sample: SkillSample,
}

/// Signed timestamp codec shared with retained discovery inputs.
pub mod sampled_time;

/// Model-body sample taken at discovery (not a search-content cache key).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillSample {
    /// The invocation-sized prefix could not be prepared.
    Unavailable,
    /// Digest covers truncation-size encoding and the filtered model body.
    Available {
        fingerprint: [u8; 32],
        warning: Option<String>,
    },
}

/// Directed live read; one entry per request gives a fixed response budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRead {
    /// Consumer-local correlation, unique among outstanding requests.
    pub request_id: u64,
    /// Bound scan on the current connection.
    pub catalog: CatalogId,
    /// Selected candidate within that scan.
    pub entry: EntryId,
}

/// Echoes the complete correlation, even when the scan no longer exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillReadReply {
    pub request: SkillRead,
    pub outcome: Result<SkillPrefix, SkillReadError>,
}

/// A read failure does not give permission to fall back to a local path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillReadError {
    UnknownCatalog,
    UnknownEntry,
    Unreadable,
}

/// Exact file prefix, bounded before lossy decoding. Consumers use the same
/// frontmatter and comment preparation as local reads.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PrefixFields")]
pub struct SkillPrefix {
    #[serde(with = "serde_bytes")]
    bytes: Vec<u8>,
    total_bytes: u64,
}

impl std::fmt::Debug for SkillPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillPrefix")
            .field("prefix_len", &self.bytes.len())
            .field("total_bytes", &self.total_bytes)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct PrefixFields {
    #[serde(with = "serde_bytes")]
    bytes: Vec<u8>,
    total_bytes: u64,
}

impl TryFrom<PrefixFields> for SkillPrefix {
    type Error = &'static str;

    fn try_from(fields: PrefixFields) -> Result<Self, Self::Error> {
        Self::new(fields.bytes, fields.total_bytes)
    }
}

impl SkillPrefix {
    /// Reject short, oversized or inconsistent replies.
    pub fn new(bytes: Vec<u8>, total_bytes: u64) -> Result<Self, &'static str> {
        if bytes.len() as u64 != total_bytes.min(MAX_SKILL_CONTENT_BYTES as u64) {
            return Err("skill prefix length disagrees with bounded source size");
        }
        Ok(Self { bytes, total_bytes })
    }

    /// Source bytes (including headers), before lossy decoding.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Observed full file size, including any unread suffix.
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}

#[cfg(test)]
mod tests;
