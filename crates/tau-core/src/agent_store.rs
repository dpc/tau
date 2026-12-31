//! Per-agent protocol event storage.
//!
//! Durable agents are CBOR event logs plus small JSON sidecars. Ephemeral
//! agents use the same in-memory [`AgentTree`] and replay event records, but
//! those records live only inside the currently running store. Writers go
//! through [`AgentStore::append_agent_event`], which applies each accepted
//! transcript event to the cached tree after persistence. Raw message facts use
//! [`AgentStore::append_agent_message_fact_at`] so their canonical append
//! precedes and cannot be vetoed by post-commit projection.

mod agent_history;
mod event_history;
pub use event_history::AgentEventHistory;
use event_history::Records;
mod history_cache;
mod loaded_tool_call_ids;
mod preparation;
mod retirement;
mod snapshot;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
#[cfg(test)]
use std::io::Write;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_history::AgentHistory;
use fs2::FileExt;
pub use history_cache::PrefetchedAgentHistory;
use loaded_tool_call_ids::LoadedToolCallIds;
pub use preparation::{AgentPreparation, RecoveredAgent};
use retirement::RetiredAgentFacts;
use serde::Deserialize;
pub use snapshot::{AgentJournalReader, AgentJournalSnapshot, read_agent_creation_record};
use tau_proto::{
    AgentId, AgentIdParseError, Event, EventName, MessageAgentTarget, NodeId, UnixMicros,
};

#[cfg(test)]
use crate::agent_checkpoint::read_checkpoint;
use crate::agent_checkpoint::{AgentSummary, read_journal_bound_checkpoint};
use crate::record_log::{MAX_RECORD_BYTES, encoded_size_with_limit};
use crate::semantic_persistence::{
    AgentCheckpointCandidate, RetentionCharge, StagedFrame, fold_memory,
};
use crate::session::{
    AgentEventParent, AgentEventValidationError, AgentJournalFoldSemantics, AgentTree,
    PersistedAgentEvent, PersistedAgentEventSeq, PersistedEventSource,
};
use crate::{PersistenceAdmissionError, PersistenceLease, SemanticPersistenceOwner};

/// Errors returned by the append-only agent store.
#[derive(Debug)]
pub enum AgentStoreError {
    /// Cold identity classification could not read the complete journal.
    IdentityProbeLimit,
    /// A managed record prefix was evicted and requires off-loop prefetch.
    HistoryNotResident {
        /// Exact prepared agent whose full history is unavailable
        /// synchronously.
        agent_id: AgentId,
    },
    /// Bounded semantic persistence admission or lifecycle failure.
    Persistence(PersistenceAdmissionError),
    CreateParentDirectory {
        path: PathBuf,
        source: io::Error,
    },
    Open {
        path: PathBuf,
        source: io::Error,
    },
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Write {
        path: PathBuf,
        source: io::Error,
    },
    Decode {
        path: PathBuf,
        source: tau_proto::DecodeError,
    },
    Encode {
        path: PathBuf,
        source: tau_proto::EncodeError,
    },
    /// Encoded record exceeded the loader's matching allocation bound.
    RecordTooLarge {
        path: PathBuf,
        record_length: u64,
        maximum: u64,
    },
    /// Another process holds the exclusive lock on this agent.
    Locked {
        path: PathBuf,
        holder: String,
    },
    InvalidAgentDir {
        path: PathBuf,
    },
    InvalidAgentId {
        agent_id: String,
        source: AgentIdParseError,
    },
    InvalidEvent {
        source: AgentEventValidationError,
    },
    /// A caller attempted raw append for an event outside the message category.
    UnsupportedRawEvent {
        /// Event name rejected by the raw message-fact append API.
        event_name: EventName,
    },
    /// A raw message fact claimed a target other than its selected journal.
    MessageFactTargetMismatch {
        /// Agent journal selected by the append caller.
        journal_agent_id: AgentId,
        /// Raw target carried by the fact, if the category supplied one.
        claimed_agent_id: Option<MessageAgentTarget>,
    },
    InvalidSequence {
        path: PathBuf,
        expected: PersistedAgentEventSeq,
        actual: PersistedAgentEventSeq,
    },
    /// Requested memory-only storage for an id already reserved on disk.
    PersistenceConflict {
        agent_id: AgentId,
        path: PathBuf,
    },
    /// A requested durable journal or its pre-existing lock file is absent.
    JournalMissing {
        /// Path whose absence prevents a stable snapshot.
        path: PathBuf,
    },
    /// A snapshot reader requested an agent outside its captured selection.
    JournalNotIncluded {
        /// Agent absent from the captured snapshot.
        agent_id: AgentId,
    },
}

#[cfg(test)]
mod tests;

impl fmt::Display for AgentStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdentityProbeLimit => f.write_str("agent identity probe exceeded journal budget"),
            Self::HistoryNotResident { agent_id } => {
                write!(
                    f,
                    "agent `{agent_id}` history requires asynchronous prefetch"
                )
            }
            Self::Persistence(source) => write!(f, "{source}"),
            Self::CreateParentDirectory { path, source } => write!(
                f,
                "failed to create parent directory for agent store {}: {source}",
                path.display()
            ),
            Self::Open { path, source } => {
                write!(f, "failed to open agent store {}: {source}", path.display())
            }
            Self::Read { path, source } => {
                write!(f, "failed to read agent store {}: {source}", path.display())
            }
            Self::Write { path, source } => {
                write!(
                    f,
                    "failed to write agent store {}: {source}",
                    path.display()
                )
            }
            Self::Decode { path, source } => write!(
                f,
                "failed to decode agent store record from {}: {source}",
                path.display()
            ),
            Self::Encode { path, source } => write!(
                f,
                "failed to encode agent store record for {}: {source}",
                path.display()
            ),
            Self::RecordTooLarge {
                path,
                record_length,
                maximum,
            } => write!(
                f,
                "agent store record for {} is {record_length} bytes; maximum is {maximum}",
                path.display()
            ),
            Self::Locked { path, holder } => write!(
                f,
                "agent lock at {} held by another process ({})",
                path.display(),
                holder.trim()
            ),
            Self::InvalidAgentDir { path } => write!(
                f,
                "invalid agent directory name (non-utf8): {}",
                path.display()
            ),
            Self::InvalidAgentId { agent_id, source } => {
                write!(f, "invalid agent id `{agent_id}`: {source}")
            }
            Self::InvalidEvent { source } => write!(f, "invalid agent event: {source}"),
            Self::UnsupportedRawEvent { event_name } => {
                write!(f, "raw append only accepts message facts, got {event_name}")
            }
            Self::MessageFactTargetMismatch {
                journal_agent_id,
                claimed_agent_id,
            } => write!(
                f,
                "message fact target `{}` does not match agent journal `{journal_agent_id}`",
                claimed_agent_id
                    .as_ref()
                    .map_or("<missing>", MessageAgentTarget::as_str)
            ),
            Self::InvalidSequence {
                path,
                expected,
                actual,
            } => write!(
                f,
                "invalid agent event sequence in {}: expected {expected}, got {actual}",
                path.display()
            ),
            Self::PersistenceConflict { agent_id, path } => write!(
                f,
                "cannot mark agent `{agent_id}` ephemeral because durable state already exists at {}",
                path.display()
            ),
            Self::JournalMissing { path } => {
                write!(f, "agent journal not found at {}", path.display())
            }
            Self::JournalNotIncluded { agent_id } => {
                write!(
                    f,
                    "agent journal `{agent_id}` is not included in this snapshot"
                )
            }
        }
    }
}

impl Error for AgentStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Persistence(source) => Some(source),
            Self::CreateParentDirectory { source, .. } => Some(source),
            Self::Open { source, .. } => Some(source),
            Self::Read { source, .. } => Some(source),
            Self::Write { source, .. } => Some(source),
            Self::Decode { source, .. } => Some(source),
            Self::Encode { source, .. } => Some(source),
            Self::InvalidAgentId { source, .. } => Some(source),
            Self::InvalidEvent { source } => Some(source),
            Self::RecordTooLarge { .. }
            | Self::IdentityProbeLimit
            | Self::HistoryNotResident { .. }
            | Self::Locked { .. }
            | Self::InvalidAgentDir { .. }
            | Self::InvalidSequence { .. }
            | Self::JournalMissing { .. }
            | Self::JournalNotIncluded { .. }
            | Self::PersistenceConflict { .. }
            | Self::UnsupportedRawEvent { .. }
            | Self::MessageFactTargetMismatch { .. } => None,
        }
    }
}

/// Persistence policy for one agent transcript.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AgentPersistenceMode {
    /// Write transcript events, metadata, and locks under the agents root.
    #[default]
    Durable,
    /// Keep transcript events and metadata in memory for this process only.
    Ephemeral,
}

impl AgentPersistenceMode {
    /// Returns true when the agent transcript should be written to disk.
    #[must_use]
    pub const fn is_durable(self) -> bool {
        matches!(self, Self::Durable)
    }

    /// Returns true when the agent transcript should stay memory-only.
    #[must_use]
    pub const fn is_ephemeral(self) -> bool {
        matches!(self, Self::Ephemeral)
    }
}

/// Content-minimized facts read without replaying an agent transcript.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentCreationFacts {
    /// The first record is a valid matching `agent.started` fact.
    Available {
        /// Timestamp attached to the first record, unless legacy zero.
        started_at: Option<UnixMicros>,
        /// Parent copied from the immutable creation fact.
        parent_agent: Option<AgentId>,
        /// Role copied from the immutable creation fact.
        role: String,
        /// Display name from current memory or a journal-bound checkpoint.
        display_name: Option<String>,
        /// Bounded projection bytes consumed.
        bytes_read: u64,
    },
    /// The journal or its first record does not exist.
    Missing,
    /// The decoded first record is not a valid matching creation fact.
    Invalid {
        /// Bounded projection bytes consumed.
        bytes_read: u64,
    },
    /// I/O, decoding, or the individual record bound prevented classification.
    Unreadable {
        /// Bounded projection bytes consumed.
        bytes_read: u64,
    },
}

impl AgentCreationFacts {
    /// Returns the aggregate enrichment charge for this projection.
    #[must_use]
    pub const fn bytes_read(&self) -> u64 {
        match self {
            Self::Available { bytes_read, .. }
            | Self::Invalid { bytes_read }
            | Self::Unreadable { bytes_read } => *bytes_read,
            Self::Missing => 0,
        }
    }
}

/// Aggregate roster-enrichment budget was too small for the next first record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentCreationFactsBudgetExceeded;

impl fmt::Display for AgentCreationFactsBudgetExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("agent creation-fact enrichment budget exceeded")
    }
}

impl Error for AgentCreationFactsBudgetExceeded {}

/// Caller-selected bounds for one shallow creation-fact projection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentCreationFactsBudget {
    /// Largest encoded first record accepted.
    pub max_record_bytes: u64,
    /// Aggregate projection bytes still available to the caller.
    pub remaining_bytes: u64,
}

fn parse_agent_id_for_store(agent_id: &str) -> Result<AgentId, AgentStoreError> {
    AgentId::parse(agent_id).map_err(|source| AgentStoreError::InvalidAgentId {
        agent_id: agent_id.to_owned(),
        source,
    })
}

/// Result of one [`AgentStore::append_agent_event_at`] call:
/// the agent-event sequence and, when the event produced a tree node,
/// that node's id. Callers maintaining a per-conversation branch
/// cursor advance it from `folded_node_id` rather than from the
/// global `tree.head()` so side-state events and context projections deferred
/// behind an applicable tool round do not sync the cursor onto another branch's
/// last fold.
#[derive(Clone, Debug)]
pub struct AgentAppendOutcome {
    /// Opaque random identity assigned before append.
    pub observation_id: tau_proto::ObservationId,
    /// Sequence assigned to the record in this agent's event stream.
    pub seq: PersistedAgentEventSeq,
    /// Last tree node produced by this event, if any. A tool terminal that
    /// closes a round reports the last drained deferred-context node; an
    /// accepted context input deferred behind that round reports `None`
    /// until closure.
    pub folded_node_id: Option<NodeId>,
    /// Selected transcript head after folding, distinct from off-branch nodes.
    pub selected_head_id: Option<NodeId>,
}

/// Agent protocol event store with a derived [`AgentTree`] cached in memory.
///
/// Each durable agent lives in its own directory under `agents_dir` (the
/// per-agent subdirectory of `state_dir`, typically
/// `<state_dir>/agents/`):
///
/// ```text
/// <agents_dir>/<agent_id>/
///   events.cbor   # length-prefixed PersistedAgentEvent stream — the source of truth
///   meta.json     # journal-bound AgentCheckpoint projection
///   lock          # exclusively flock'd while this store has the agent loaded for write
/// ```
///
/// Ephemeral agents are explicitly marked before their first write and keep the
/// same event stream, metadata, and folded tree in memory only. Existing
/// durable agent dirs are loaded lazily. Startup constructs an empty store and
/// loads individual agent trees on first access. Flocks are still taken lazily
/// on first durable write so read-only consumers (e.g. inspection commands)
/// don't contend with a running daemon.
///
/// Durable frame failures return their original I/O error after an exact-EOF
/// rollback. If truncation cannot restore that EOF, the store poisons only that
/// journal and rejects later appends before reopening it. Harness-managed
/// stores admit exclusive incremental folds through the lifecycle-owned
/// persistence engine; ordinary public constructors are read-only inspection
/// views.
///
/// Durable replay and memory-only parity follow
/// `ARCH-tau-core`.
#[derive(Debug)]
pub struct AgentStore {
    /// Authenticated writer provenance for new occurrences, never inferred on
    /// read.
    trace_origin: Option<crate::AgentTraceOrigin>,
    agents_dir: PathBuf,
    /// Default persistence for agents without a per-agent ephemeral override.
    default_persistence: AgentPersistenceMode,
    /// Whether test fixture appends prepare missing managed streams on demand.
    #[cfg(any(test, feature = "test-persistence"))]
    fixture_auto_prepare: bool,
    /// Trees for read-only inspection, memory-only agents, and not-yet-prepared
    /// fixtures. Prepared durable trees belong only to `managed_projections`.
    agents: HashMap<AgentId, AgentTree>,
    /// Exact non-persisted tool-call identities from loaded and retired trees.
    loaded_tool_call_ids: LoadedToolCallIds,
    /// Agents whose validated stream begins with their immutable creation fact.
    created_agents: HashSet<AgentId>,
    /// Memory-only agent ids owned by this process.
    ephemeral_agents: HashSet<AgentId>,
    /// Replay records for memory-only agents.
    ephemeral_events: HashMap<AgentId, Vec<PersistedAgentEvent>>,
    /// Journal-derived summaries retained alongside loaded durable trees.
    summaries: HashMap<AgentId, AgentSummary>,
    /// Unique Harness-lifecycle persistence owner for managed durable streams.
    persistence_owner: Option<Arc<SemanticPersistenceOwner>>,
    /// Exact prepared generation capability for each durable live stream.
    persistence_leases: HashMap<AgentId, PersistenceLease>,
    /// Atomic per-agent fold, summary, records, and encoded-charge projection
    /// for managed streams.
    managed_projections: HashMap<AgentId, ManagedAgentProjection>,
    /// Immutable historical facts, with no tree or write authority.
    retired_agents: HashMap<AgentId, RetiredAgentFacts>,
}

/// Only new reservations need a first-frame proof to create the journal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentJournalOrigin {
    ReservedNew,
    ExistingPrepared,
}

/// Exclusive live projection advanced after admitting one managed agent frame.
#[derive(Clone, Debug)]
struct ManagedAgentProjection {
    /// How this generation acquired its lease, independent of replay length.
    origin: AgentJournalOrigin,
    /// Deterministic transcript fold.
    tree: AgentTree,
    /// Journal-derived list/checkpoint summary.
    summary: AgentSummary,
    /// Accepted replay cache and exact facts retained independently of its
    /// records.
    history: AgentHistory,
}

impl ManagedAgentProjection {
    /// Constructs an empty prepared projection with no retained charge.
    fn empty(agent_id: AgentId) -> Self {
        Self {
            origin: AgentJournalOrigin::ReservedNew,
            tree: AgentTree::from_events(agent_id, &[]),
            summary: AgentSummary::default(),
            history: AgentHistory::default(),
        }
    }

    /// Constructs a replay projection and derives its saturating encoded
    /// charge.
    fn from_replay(
        tree: AgentTree,
        summary: AgentSummary,
        events: Vec<PersistedAgentEvent>,
    ) -> Self {
        Self {
            origin: AgentJournalOrigin::ExistingPrepared,
            tree,
            summary,
            history: AgentHistory::from_records(events),
        }
    }
}

impl AgentStore {
    /// Bind newly appended records to this harness's immutable startup
    /// identity.
    pub fn bind_trace_origin(&mut self, session_id: tau_proto::SessionId, project_root: &Path) {
        use std::os::unix::ffi::OsStrExt as _;
        self.trace_origin = Some(crate::AgentTraceOrigin {
            session_id,
            project_root: project_root.as_os_str().as_bytes().to_vec(),
        });
    }

    #[cfg(any(test, feature = "test-persistence"))]
    fn wait_for_fixture_durability(&self) -> Result<(), AgentStoreError> {
        if !self.fixture_auto_prepare {
            return Ok(());
        }
        let owner = self
            .persistence_owner
            .as_ref()
            .expect("managed fixture retains its persistence owner");
        owner
            .wait_for_fixture_durability()
            .map_err(AgentStoreError::Persistence)
    }

    #[cfg(any(test, feature = "test-persistence"))]
    fn prepare_fixture_agent(&mut self, agent_id: &AgentId) -> Result<(), AgentStoreError> {
        let directory = self.agent_dir(agent_id.as_str());
        fs::create_dir_all(&directory).map_err(|source| {
            AgentStoreError::CreateParentDirectory {
                path: directory.clone(),
                source,
            }
        })?;
        for path in [directory.join("lock"), directory.join("events.cbor")] {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|source| AgentStoreError::Open { path, source })?;
        }
        self.prepare_existing_agent(agent_id.as_str())
    }

    /// Rebuilds the runtime-only index from the same tree set exposed by
    /// [`Self::agents`].
    fn rebuild_loaded_tool_call_ids(&mut self) {
        self.loaded_tool_call_ids
            .rebuild(Self::loaded_trees(&self.managed_projections, &self.agents));
    }

    /// Prefer managed projections over any overlapping inspection trees.
    fn loaded_trees<'a>(
        managed: &'a HashMap<AgentId, ManagedAgentProjection>,
        agents: &'a HashMap<AgentId, AgentTree>,
    ) -> impl Iterator<Item = &'a AgentTree> {
        managed.values().map(|projection| &projection.tree).chain(
            agents
                .iter()
                .filter_map(|(id, tree)| (!managed.contains_key(id)).then_some(tree)),
        )
    }

    fn require_mutation_authority(&self) -> Result<(), AgentStoreError> {
        if self.default_persistence.is_durable() && self.persistence_owner.is_none() {
            return Err(AgentStoreError::Persistence(
                PersistenceAdmissionError::Unavailable,
            ));
        }
        Ok(())
    }
    /// Opens the agent store rooted at `agents_dir`, eagerly loading
    /// every agent subdirectory found there.
    ///
    /// Cost is O(total bytes across every agent's `events.cbor`),
    /// so this is intended for read-only inspection callers (e.g.
    /// `tau agent list`) that genuinely need every tree resident in
    /// memory. Daemon startup should use [`Self::open_lazy`] and
    /// load individual trees on demand via [`Self::load_agent`].
    pub fn open(agents_dir: impl Into<PathBuf>) -> Result<Self, AgentStoreError> {
        let agents_dir = agents_dir.into();
        let mut store = Self::open_lazy(agents_dir.clone())?;
        for entry in fs::read_dir(&agents_dir).map_err(|source| AgentStoreError::Read {
            path: agents_dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| AgentStoreError::Read {
                path: agents_dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let events_path = path.join("events.cbor");
            if !events_path.exists() {
                continue;
            }
            let agent_id_str = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| AgentStoreError::InvalidAgentDir { path: path.clone() })?;
            store.load_agent_if_needed(agent_id_str)?;
        }
        Ok(store)
    }

    /// Opens the agent store rooted at `agents_dir` without
    /// loading agent event logs. Individual agents are loaded on
    /// write; callers that need a pre-existing tree should use
    /// [`Self::open`].
    pub fn open_lazy(agents_dir: impl Into<PathBuf>) -> Result<Self, AgentStoreError> {
        Ok(Self::read_only(agents_dir))
    }

    fn read_only(agents_dir: impl Into<PathBuf>) -> Self {
        let agents_dir = agents_dir.into();
        Self {
            agents_dir,
            trace_origin: None,
            default_persistence: AgentPersistenceMode::Durable,
            #[cfg(any(test, feature = "test-persistence"))]
            fixture_auto_prepare: false,
            agents: HashMap::new(),
            loaded_tool_call_ids: LoadedToolCallIds::default(),
            created_agents: HashSet::new(),
            ephemeral_agents: HashSet::new(),
            ephemeral_events: HashMap::new(),
            summaries: HashMap::new(),
            persistence_owner: None,
            persistence_leases: HashMap::new(),
            managed_projections: HashMap::new(),
            retired_agents: HashMap::new(),
        }
    }

    /// Opens a managed fixture writer when test persistence support is active.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn open_fixture(agents_dir: impl Into<PathBuf>) -> Result<Self, AgentStoreError> {
        let owner = Arc::new(
            SemanticPersistenceOwner::new(Default::default())
                .map_err(AgentStoreError::Persistence)?,
        );
        let agents_dir = agents_dir.into();
        let mut store = Self::open_managed(agents_dir.clone(), owner)?;
        for entry in fs::read_dir(&agents_dir).map_err(|source| AgentStoreError::Read {
            path: agents_dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| AgentStoreError::Read {
                path: agents_dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_dir() || !path.join("events.cbor").exists() {
                continue;
            }
            let agent_id = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| AgentStoreError::InvalidAgentDir { path: path.clone() })?;
            store.load_agent_if_needed(agent_id)?;
        }
        store.fixture_auto_prepare = true;
        Ok(store)
    }

    /// Opens a process-local agent store without reading or creating
    /// `agents_dir`.
    pub fn open_memory_only(agents_dir: impl Into<PathBuf>) -> Self {
        Self {
            agents_dir: agents_dir.into(),
            trace_origin: None,
            default_persistence: AgentPersistenceMode::Ephemeral,
            #[cfg(any(test, feature = "test-persistence"))]
            fixture_auto_prepare: false,
            agents: HashMap::new(),
            loaded_tool_call_ids: LoadedToolCallIds::default(),
            created_agents: HashSet::new(),
            ephemeral_agents: HashSet::new(),
            ephemeral_events: HashMap::new(),
            summaries: HashMap::new(),
            persistence_owner: None,
            persistence_leases: HashMap::new(),
            managed_projections: HashMap::new(),
            retired_agents: HashMap::new(),
        }
    }

    /// Opens a durable store managed by the unique Harness persistence owner.
    pub fn open_managed(
        agents_dir: impl Into<PathBuf>,
        owner: Arc<SemanticPersistenceOwner>,
    ) -> Result<Self, AgentStoreError> {
        let agents_dir = agents_dir.into();
        owner
            .prepare_root(agents_dir.clone())
            .map_err(AgentStoreError::Persistence)?;
        Ok(Self {
            agents_dir,
            trace_origin: None,
            default_persistence: AgentPersistenceMode::Durable,
            #[cfg(any(test, feature = "test-persistence"))]
            fixture_auto_prepare: false,
            agents: HashMap::new(),
            loaded_tool_call_ids: LoadedToolCallIds::default(),
            created_agents: HashSet::new(),
            ephemeral_agents: HashSet::new(),
            ephemeral_events: HashMap::new(),
            summaries: HashMap::new(),
            persistence_owner: Some(owner),
            persistence_leases: HashMap::new(),
            managed_projections: HashMap::new(),
            retired_agents: HashMap::new(),
        })
    }

    /// Returns whether `agent_id` must use the process-local replay stream.
    fn agent_is_memory_only(&self, agent_id: &AgentId) -> bool {
        self.default_persistence.is_ephemeral() || self.ephemeral_agents.contains(agent_id)
    }

    /// Borrow the process-local journal, returning an empty slice for a
    /// memory-only agent without records and `None` for durable agents.
    #[must_use]
    pub fn ephemeral_agent_records(&self, id: &AgentId) -> Option<&[PersistedAgentEvent]> {
        self.agent_is_memory_only(id).then(|| {
            self.ephemeral_events
                .get(id)
                .map(Vec::as_slice)
                .unwrap_or_default()
        })
    }

    /// Reports whether this store keeps every agent entirely in memory.
    pub fn is_memory_only(&self) -> bool {
        self.default_persistence.is_ephemeral()
    }

    fn load_agent_if_needed(&mut self, agent_id: &str) -> Result<(), AgentStoreError> {
        let aid = parse_agent_id_for_store(agent_id)?;
        #[cfg(any(test, feature = "test-persistence"))]
        if self.fixture_auto_prepare && !self.persistence_leases.contains_key(&aid) {
            return self.prepare_fixture_agent(&aid);
        }
        if self.agents.contains_key(&aid) || self.agent_is_memory_only(&aid) {
            return Ok(());
        }
        let events_path = self.agent_dir(agent_id).join("events.cbor");
        if !events_path.exists() {
            return Ok(());
        }
        let events = load_agent_events(&events_path)?;
        let tree = AgentTree::try_from_events(aid.clone(), &events)
            .map_err(|source| AgentStoreError::InvalidEvent { source })?;
        let mut summary = AgentSummary::default();
        for record in &events {
            summary.apply(record);
        }
        if records_begin_with_creation(&aid, &events) {
            self.created_agents.insert(aid.clone());
        }
        self.summaries.insert(aid.clone(), summary);
        self.loaded_tool_call_ids.extend_nodes(tree.nodes().iter());
        self.agents.insert(aid, tree);
        Ok(())
    }

    /// Returns the path to one agent's directory (created lazily on
    /// write).
    fn agent_dir(&self, agent_id: &str) -> PathBuf {
        self.agents_dir.join(agent_id)
    }

    /// Reserves one new durable agent and derives its canonical journal path.
    pub fn reserve_new_agent(
        &mut self,
        agent_id: &str,
    ) -> Result<PersistenceLease, AgentStoreError> {
        let agent_id = parse_agent_id_for_store(agent_id)?;
        let live_path = self.agent_dir(agent_id.as_str());
        if self.ephemeral_agents.contains(&agent_id)
            || self.retired_agents.contains_key(&agent_id)
            || agent_path_reserves_id(&live_path)
            || path_reserves_id(&retired_agent_tombstone(&self.agents_dir, &agent_id))
        {
            return Err(AgentStoreError::PersistenceConflict {
                agent_id,
                path: live_path,
            });
        }
        let owner = self
            .persistence_owner
            .as_ref()
            .ok_or(AgentStoreError::Persistence(
                PersistenceAdmissionError::Unavailable,
            ))?;
        let lease = owner
            .reserve_new_agent(agent_id.clone(), live_path.join("events.cbor"))
            .map_err(AgentStoreError::Persistence)?;
        self.persistence_leases
            .insert(agent_id.clone(), lease.clone());
        self.managed_projections
            .insert(agent_id.clone(), ManagedAgentProjection::empty(agent_id));
        Ok(lease)
    }

    /// Explicitly prepares and strictly recovers one existing durable agent.
    pub fn prepare_existing_agent(&mut self, agent_id: &str) -> Result<(), AgentStoreError> {
        let agent_id = parse_agent_id_for_store(agent_id)?;
        if self.persistence_leases.contains_key(&agent_id) {
            return Ok(());
        }
        let recovered = self.existing_agent_preparation(&agent_id)?.recover()?;
        self.install_recovered_agent(recovered)
    }

    /// Releases every managed agent generation before shutdown.
    pub fn release_managed_agents(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<(), AgentStoreError> {
        let Some(owner) = self.persistence_owner.as_ref() else {
            return Ok(());
        };
        let leases: Vec<_> = self.persistence_leases.values().cloned().collect();
        if !leases.is_empty() {
            owner
                .release_at_session_shutdown(&leases, timeout, None)
                .map_err(AgentStoreError::Persistence)?;
        }
        self.finish_managed_release();
        Ok(())
    }

    /// Clones the exact active leases for one Harness-owned group release.
    #[must_use]
    pub fn managed_persistence_leases(&self) -> Vec<PersistenceLease> {
        self.persistence_leases.values().cloned().collect()
    }

    /// Captures one exact managed generation without I/O or physical lock
    /// custody.
    #[must_use]
    pub fn managed_persistence_lease(&self, agent_id: &AgentId) -> Option<PersistenceLease> {
        self.persistence_leases.get(agent_id).cloned()
    }

    /// Returns whether the unique owner prepared this exact durable agent.
    #[must_use]
    pub fn has_managed_persistence_lease(&self, agent_id: &AgentId) -> bool {
        self.persistence_leases.contains_key(agent_id)
    }

    /// Drops live projections only after their group release completed.
    pub fn finish_managed_release(&mut self) {
        self.persistence_leases.clear();
        self.managed_projections.clear();
        self.retired_agents.clear();
        self.loaded_tool_call_ids.clear_retired();
        self.rebuild_loaded_tool_call_ids();
    }

    /// Relinquishes live ownership, captures a strict read-only snapshot, then
    /// disposes the exact maintenance generations.
    pub fn capture_managed_snapshot(
        &mut self,
        included: impl IntoIterator<Item = AgentId>,
        timeout: std::time::Duration,
    ) -> Result<AgentJournalSnapshot, AgentStoreError> {
        let owner =
            self.persistence_owner
                .as_ref()
                .cloned()
                .ok_or(AgentStoreError::Persistence(
                    PersistenceAdmissionError::Unavailable,
                ))?;
        let included: Vec<_> = included.into_iter().collect();
        let leases: Vec<_> =
            included
                .iter()
                .map(|agent_id| {
                    self.persistence_leases.get(agent_id).cloned().ok_or(
                        AgentStoreError::Persistence(PersistenceAdmissionError::NotPrepared),
                    )
                })
                .collect::<Result<_, _>>()?;
        owner
            .release_for_maintenance(&leases, timeout)
            .map_err(AgentStoreError::Persistence)?;
        owner
            .claim_maintenance(&leases)
            .map_err(AgentStoreError::Persistence)?;
        let snapshot = AgentJournalSnapshot::capture(&self.agents_dir, included.iter().cloned());
        let finish = owner.finish_maintenance(&leases);
        for agent_id in included {
            self.persistence_leases.remove(&agent_id);
            self.managed_projections.remove(&agent_id);
            self.retired_agents.remove(&agent_id);
        }
        self.rebuild_loaded_tool_call_ids();
        finish.map_err(AgentStoreError::Persistence)?;
        snapshot
    }

    /// Returns whether an agent already exists in memory or on disk.
    ///
    /// A durable `events.cbor` log reserves the id even when this lazy store
    /// has not loaded that agent yet. An obsolete metadata-only directory
    /// does not.
    #[must_use]
    pub fn agent_id_is_reserved(&self, agent_id: &str) -> bool {
        let Ok(aid) = AgentId::parse(agent_id) else {
            return false;
        };
        if self.managed_projections.contains_key(&aid)
            || self.retired_agents.contains_key(&aid)
            || self.agents.contains_key(&aid)
        {
            return true;
        }
        if self.ephemeral_agents.contains(&aid) {
            return true;
        }
        if self.default_persistence.is_ephemeral() {
            return false;
        }
        agent_path_reserves_id(&self.agent_dir(agent_id))
            || path_reserves_id(&retired_agent_tombstone(&self.agents_dir, &aid))
    }

    /// Returns whether an agent has a loaded or journal-backed semantic
    /// identity.
    ///
    /// A `meta.json`-only artifact deliberately does not satisfy this routing
    /// predicate.
    #[must_use]
    pub fn agent_is_known_for_routing(&self, agent_id: &str) -> bool {
        let Ok(aid) = AgentId::parse(agent_id) else {
            return false;
        };
        self.agent_has_committed_identity(&aid)
    }

    /// Returns whether strict history starts with the agent's creation fact.
    ///
    /// Empty cached trees and zero-length journal artifacts are deliberately
    /// excluded: they reserve an id but cannot establish routing identity.
    #[must_use]
    pub fn agent_has_committed_identity(&self, agent_id: &AgentId) -> bool {
        self.local_agent_identity(agent_id).unwrap_or_else(|| {
            self.agent_events(agent_id.as_str())
                .is_ok_and(|events| records_begin_with_creation(agent_id, &events))
        })
    }

    /// Answer the routing predicate without I/O, or return None for cold
    /// durable storage.
    #[must_use]
    pub fn local_agent_identity(&self, agent_id: &AgentId) -> Option<bool> {
        if let Some(projection) = self.managed_projections.get(agent_id) {
            return Some(
                projection
                    .history
                    .first_record
                    .as_ref()
                    .is_some_and(|record| {
                        records_begin_with_creation(agent_id, std::slice::from_ref(record))
                    }),
            );
        }
        if let Some(facts) = self.retired_agents.get(agent_id) {
            return Some(facts.creation_record.is_some());
        }
        if self.created_agents.contains(agent_id) {
            return Some(true);
        }
        if let Some(events) = self.ephemeral_events.get(agent_id) {
            return Some(records_begin_with_creation(agent_id, events));
        }

        self.agent_is_memory_only(agent_id).then_some(false)
    }

    /// Capture a read-only cold request without acquiring any writer authority.
    pub fn agent_identity_probe(&self, agent_id: &AgentId) -> AgentIdentityProbe {
        AgentIdentityProbe {
            id: agent_id.clone(),
            path: self.agent_dir(agent_id.as_str()).join("events.cbor"),
            owner: self.persistence_owner.clone(),
        }
    }

    /// Marks an agent id as memory-only before its first transcript write.
    ///
    /// The id must not already have a durable reservation, journal or
    /// retired-ID tombstone. Once marked, all future event operations for this
    /// id stay process-local and [`Self::agent_events`] returns the in-memory
    /// replay stream.
    pub fn mark_agent_ephemeral(&mut self, agent_id: &str) -> Result<(), AgentStoreError> {
        let aid = parse_agent_id_for_store(agent_id)?;
        let agent_dir = self.agent_dir(agent_id);
        if self.managed_projections.contains_key(&aid)
            || self.retired_agents.contains_key(&aid)
            || (self.default_persistence.is_durable()
                && (agent_path_reserves_id(&agent_dir)
                    || path_reserves_id(&retired_agent_tombstone(&self.agents_dir, &aid))))
        {
            return Err(AgentStoreError::PersistenceConflict {
                agent_id: aid,
                path: agent_dir,
            });
        }
        self.ephemeral_agents.insert(aid);
        Ok(())
    }

    /// Returns the persistence policy currently known for `agent_id`.
    #[must_use]
    pub fn agent_persistence(&self, agent_id: &str) -> AgentPersistenceMode {
        let Ok(agent_id) = AgentId::parse(agent_id) else {
            return AgentPersistenceMode::Durable;
        };
        if self.agent_is_memory_only(&agent_id) {
            AgentPersistenceMode::Ephemeral
        } else {
            AgentPersistenceMode::Durable
        }
    }

    /// Returns the first retained creation record without filesystem access.
    ///
    /// The exact sequence, metadata and observation identity remain available
    /// independently of the replay-record cache.
    #[must_use]
    pub fn loaded_agent_creation_record(&self, agent_id: &AgentId) -> Option<&PersistedAgentEvent> {
        let record = if let Some(projection) = self.managed_projections.get(agent_id) {
            projection.history.first_record.as_ref()
        } else if let Some(facts) = self.retired_agents.get(agent_id) {
            facts.creation_record.as_ref()
        } else {
            self.ephemeral_events
                .get(agent_id)
                .and_then(|events| events.first())
        }?;
        matches!(&record.event, Event::AgentStarted(started) if &started.agent_id == agent_id)
            .then_some(record)
    }

    /// Returns the accepted record count for a prepared or memory-only agent.
    ///
    /// `None` denotes an unprepared agent, not an empty accepted stream.
    #[must_use]
    pub fn loaded_agent_record_count(&self, agent_id: &AgentId) -> Option<u64> {
        self.managed_projections
            .get(agent_id)
            .map(|projection| projection.history.accepted_count)
            .or_else(|| {
                self.ephemeral_events
                    .get(agent_id)
                    .map(|records| records.len() as u64)
            })
    }

    /// Derive the same reservation-aware prompt cursor from uncached history.
    #[must_use]
    pub fn next_prompt_index_in(records: &[PersistedAgentEvent]) -> u64 {
        AgentHistory::next_prompt_index_in(records)
    }

    /// Returns the next numeric prompt suffix without reading a managed
    /// journal.
    ///
    /// The cursor includes normal prompts, reserved successors, dispatch
    /// starts, and standalone-compaction transaction ids (started or reserved
    /// by a failure or automatic terminal decision), including unselected
    /// branches and closed decisions that never started.
    #[must_use]
    pub fn loaded_next_prompt_index(&self, agent_id: &AgentId) -> Option<u64> {
        self.managed_projections
            .get(agent_id)
            .map(|projection| projection.history.next_prompt_index)
            .or_else(|| {
                self.ephemeral_events
                    .get(agent_id)
                    .map(|records| AgentHistory::next_prompt_index_in(records))
            })
    }

    /// Tests exact internal-message texts across all accepted branches without
    /// reading storage or requiring the accepted replay cache to be resident.
    ///
    /// `None` denotes an unprepared agent. Managed facts advance atomically
    /// with accepted append/replay; ephemeral agents scan their in-memory log.
    #[must_use]
    pub fn loaded_internal_prompt_matches(
        &self,
        agent_id: &AgentId,
        matches_text: impl Fn(&str) -> bool,
    ) -> Option<bool> {
        if let Some(projection) = self.managed_projections.get(agent_id) {
            return Some(
                projection
                    .history
                    .internal_prompt_texts
                    .keys()
                    .any(|text| matches_text(text)),
            );
        }
        self.ephemeral_events.get(agent_id).map(|records| {
            records
                .iter()
                .filter_map(|record| AgentHistory::internal_prompt_text(&record.event))
                .any(matches_text)
        })
    }

    /// Like `loaded_internal_prompt_matches`, but only for inputs after the
    /// agent's last successful ordinary inference, regardless of branch.
    #[must_use]
    pub fn loaded_unanswered_internal_prompt_matches(
        &self,
        agent_id: &AgentId,
        matches_text: impl Fn(&str) -> bool,
    ) -> Option<bool> {
        if let Some(projection) = self.managed_projections.get(agent_id) {
            let history = &projection.history;
            return Some(history.internal_prompt_texts.iter().any(|(text, &seq)| {
                history.last_success_seq.is_none_or(|last| seq > last) && matches_text(text)
            }));
        }
        self.ephemeral_events.get(agent_id).map(|records| {
            records
                .iter()
                .rev()
                .take_while(|record| !AgentHistory::successful_inference(&record.event))
                .filter_map(|record| AgentHistory::internal_prompt_text(&record.event))
                .any(matches_text)
        })
    }

    /// Resolves the first accepted declaration of a historical tool-call id.
    ///
    /// This never reads storage and deliberately differs from last-wins
    /// recovery maps. A declaration remains addressable after leaving the
    /// selected branch.
    #[must_use]
    pub fn loaded_tool_declaration_ref(
        &self,
        agent_id: &AgentId,
        call_id: &tau_proto::ToolCallId,
    ) -> Option<tau_proto::ToolCallRef> {
        if let Some(projection) = self.managed_projections.get(agent_id) {
            return projection.history.tool_declarations.get(call_id).cloned();
        }
        self.ephemeral_events
            .get(agent_id)
            .and_then(|records| AgentHistory::tool_declaration_in(records, call_id))
    }

    /// Returns the first retained creation fact without filesystem access.
    ///
    /// Live routing must not fall back to reading an unloaded journal. Managed
    /// durable projections and ephemeral histories share this immutable view.
    #[must_use]
    pub fn loaded_agent_creation(
        &self,
        agent_id: &AgentId,
    ) -> Option<(&tau_proto::AgentStarted, Option<UnixMicros>)> {
        let record = self.loaded_agent_creation_record(agent_id)?;
        let Event::AgentStarted(started) = &record.event else {
            return None;
        };
        (&started.agent_id == agent_id).then_some((
            started,
            (record.recorded_at != UnixMicros::new(0)).then_some(record.recorded_at),
        ))
    }

    /// Reads one bounded creation fact and current display-name projection.
    ///
    /// This method never scans beyond the first journal record, repairs a
    /// checkpoint, acquires a writer lock, or mutates the store.
    ///
    /// # Errors
    ///
    /// Returns [`AgentCreationFactsBudgetExceeded`] when a first record fits
    /// the individual record limit but exceeds `remaining_bytes`.
    pub fn agent_creation_facts(
        &self,
        agent_id: &AgentId,
        budget: AgentCreationFactsBudget,
    ) -> Result<AgentCreationFacts, AgentCreationFactsBudgetExceeded> {
        let AgentCreationFactsBudget {
            max_record_bytes,
            remaining_bytes,
        } = budget;
        let retained = self
            .managed_projections
            .get(agent_id)
            .map(|projection| {
                (
                    projection.history.first_record.as_ref(),
                    projection.tree.display_name(),
                )
            })
            .or_else(|| {
                self.retired_agents.get(agent_id).map(|facts| {
                    (
                        facts.creation_record.as_ref(),
                        facts.display_name.as_deref(),
                    )
                })
            });
        if let Some((record, display_name)) = retained {
            let Some(record) = record else {
                return Ok(AgentCreationFacts::Missing);
            };
            let Some(record_bytes) = encoded_size_with_limit(record, max_record_bytes) else {
                return Ok(AgentCreationFacts::Unreadable { bytes_read: 0 });
            };
            let projected_bytes = record_bytes
                .saturating_add(display_name.map_or(0, |display_name| display_name.len() as u64));
            if remaining_bytes < projected_bytes {
                return Err(AgentCreationFactsBudgetExceeded);
            }
            return Ok(agent_creation_facts_from_record(
                agent_id,
                record,
                display_name.map(str::to_owned),
                projected_bytes,
            ));
        }
        if self.agent_is_memory_only(agent_id) {
            let Some(record) = self
                .ephemeral_events
                .get(agent_id)
                .and_then(|events| events.first())
            else {
                return Ok(AgentCreationFacts::Missing);
            };
            let display_name = self.agents.get(agent_id).and_then(AgentTree::display_name);
            let Some(record_bytes) = encoded_size_with_limit(record, max_record_bytes) else {
                return Ok(AgentCreationFacts::Unreadable { bytes_read: 0 });
            };
            let projected_bytes = record_bytes
                .saturating_add(display_name.map_or(0, |display_name| display_name.len() as u64));
            if remaining_bytes < projected_bytes {
                return Err(AgentCreationFactsBudgetExceeded);
            }
            return Ok(agent_creation_facts_from_record(
                agent_id,
                record,
                display_name.map(str::to_owned),
                projected_bytes,
            ));
        }

        let path = self.agent_dir(agent_id.as_str()).join("events.cbor");
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(AgentCreationFacts::Missing);
            }
            Err(_) => {
                return Ok(AgentCreationFacts::Unreadable { bytes_read: 0 });
            }
        };
        if crate::semantic_persistence::admit_read_only_agent_journal(&path).is_err() {
            return Ok(AgentCreationFacts::Unreadable { bytes_read: 0 });
        }
        let record_length = match crate::record_log::read_record_length(&mut file) {
            Ok(Some(length)) => length,
            Ok(None) => {
                return Ok(AgentCreationFacts::Missing);
            }
            Err(_) => {
                return Ok(AgentCreationFacts::Unreadable { bytes_read: 0 });
            }
        };
        if max_record_bytes < record_length {
            return Ok(AgentCreationFacts::Unreadable { bytes_read: 0 });
        }
        if remaining_bytes < record_length {
            return Err(AgentCreationFactsBudgetExceeded);
        }
        let mut bytes = vec![0; record_length as usize];
        if file.read_exact(&mut bytes).is_err() {
            return Ok(AgentCreationFacts::Unreadable {
                bytes_read: record_length,
            });
        }
        let record = match tau_proto::decode_message_from_slice::<PersistedAgentEvent>(&bytes) {
            Ok(record) => record,
            Err(_) => {
                return Ok(AgentCreationFacts::Unreadable {
                    bytes_read: record_length,
                });
            }
        };
        if let Some(owner) = &self.persistence_owner
            && owner.agent_load_policy_bound()
        {
            if owner
                .authorize_agent_records(agent_id, std::slice::from_ref(&record))
                .is_err()
            {
                return Ok(AgentCreationFacts::Unreadable {
                    bytes_read: record_length,
                });
            }
            // An inactive checkpoint can name a later writer from another
            // project.
            let name = match &record.event {
                Event::AgentStarted(started) => started.display_name.clone(),
                _ => None,
            };
            return Ok(agent_creation_facts_from_record(
                agent_id,
                &record,
                name,
                record_length,
            ));
        }
        let in_memory_display_name = self.agents.get(agent_id).and_then(AgentTree::display_name);
        let checkpoint_path = self.agent_dir(agent_id.as_str()).join("meta.json");
        let display_projection_bytes = if let Some(display_name) = &in_memory_display_name {
            display_name.len() as u64
        } else {
            fs::metadata(&checkpoint_path)
                .ok()
                .map_or(0, |metadata| metadata.len())
        };
        if record_length.saturating_add(display_projection_bytes) > remaining_bytes {
            return Err(AgentCreationFactsBudgetExceeded);
        }
        let display_name = match in_memory_display_name {
            Some(display_name) => Some(display_name.to_owned()),
            None => read_journal_bound_checkpoint(
                &self.agent_dir(agent_id.as_str()).join("meta.json"),
                agent_id,
                &mut file,
            )
            .ok()
            .and_then(|checkpoint| checkpoint.summary.display_name),
        };
        Ok(agent_creation_facts_from_record(
            agent_id,
            &record,
            display_name,
            record_length.saturating_add(display_projection_bytes),
        ))
    }

    /// Appends one validated semantic event to the per-agent event stream and
    /// applies it to the in-memory tree.
    ///
    /// Durable agents write the record to disk; ephemeral agents keep the same
    /// record in memory. In both cases the derived [`AgentTree`] is populated
    /// from the accepted record here, so the replay stream and tree cannot
    /// drift.
    ///
    /// Convenience wrapper around
    /// [`AgentStore::append_agent_event_at`] that uses the
    /// agent tree's current head as the fold parent.
    ///
    /// # Errors
    ///
    /// Returns [`AgentStoreError`] for invalid ids or events, lock and file
    /// failures, and poisoned durable journals. A frame I/O failure returns its
    /// original error after successful rollback.
    pub fn append_agent_event(
        &mut self,
        agent_id: &str,
        source: Option<PersistedEventSource>,
        event: Event,
    ) -> Result<AgentAppendOutcome, AgentStoreError> {
        self.append_agent_event_at(
            agent_id,
            source,
            AgentEventParent::InheritHead,
            event,
            UnixMicros::now(),
        )
    }

    /// Like [`AgentStore::append_agent_event`] but folds the
    /// event onto an explicit fold parent instead of the agent
    /// tree's current write cursor. The harness uses this when
    /// publishing on a conversation's behalf, so cross-conversation
    /// events don't have to bounce a shared `head` cursor through
    /// `UiNavigateTree`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentStoreError`] for invalid ids, events, parents, locks,
    /// foreground I/O, or a journal poisoned by an unrestored prior write.
    /// State advances after the complete frame write, before background sync.
    pub fn append_agent_event_at(
        &mut self,
        agent_id: &str,
        source: Option<PersistedEventSource>,
        parent: AgentEventParent,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<AgentAppendOutcome, AgentStoreError> {
        self.append_agent_event_at_with_observation_id(
            agent_id,
            source,
            parent,
            event,
            recorded_at,
            tau_proto::ObservationId::random(),
        )
    }

    /// Appends an event with an identity allocated by the observation producer.
    ///
    /// This supports best-effort observations whose relationships must retain
    /// the identity even when append fails. The identity carries no
    /// ordering meaning.
    ///
    /// # Errors
    ///
    /// Returns the same validation and append failures as
    /// [`Self::append_agent_event_at`].
    pub fn append_agent_event_at_with_observation_id(
        &mut self,
        agent_id: &str,
        source: Option<PersistedEventSource>,
        mut parent: AgentEventParent,
        event: Event,
        recorded_at: UnixMicros,
        observation_id: tau_proto::ObservationId,
    ) -> Result<AgentAppendOutcome, AgentStoreError> {
        self.require_mutation_authority()?;
        let sid = parse_agent_id_for_store(agent_id)?;
        let persistence = self.agent_persistence(agent_id);
        #[cfg(any(test, feature = "test-persistence"))]
        if persistence.is_durable()
            && self.fixture_auto_prepare
            && !self.persistence_leases.contains_key(&sid)
        {
            if self.agent_dir(agent_id).join("events.cbor").exists() {
                self.prepare_fixture_agent(&sid)?;
            } else if matches!(event, Event::AgentStarted(_)) {
                self.reserve_new_agent(agent_id)?;
            } else {
                self.prepare_fixture_agent(&sid)?;
            }
        }
        if persistence.is_durable() {
            let outcome = self.append_managed_agent_event(
                sid,
                source,
                parent,
                event,
                recorded_at,
                observation_id,
            )?;
            #[cfg(any(test, feature = "test-persistence"))]
            self.wait_for_fixture_durability()?;
            return Ok(outcome);
        }
        let tree = self
            .agents
            .entry(sid.clone())
            .or_insert_with(|| AgentTree::from_events(sid.clone(), &[]));
        if parent == AgentEventParent::InheritHead
            && let Event::ProviderResponseFinished(response) = &event
            && let Some(through) = tree.marked_inference_through(&response.agent_prompt_id)
        {
            parent = AgentEventParent::from_head(through);
        }
        let next_seq = tree.next_event_seq();
        let record = PersistedAgentEvent {
            trace_origin: self.trace_origin.clone(),
            observation_id,
            seq: next_seq,
            source,
            fold_semantics: AgentJournalFoldSemantics::for_new_event(&event),
            event,
            parent,
            recorded_at,
        };
        tree.validate_persisted_event(&record)
            .map_err(|source| AgentStoreError::InvalidEvent { source })?;
        self.ephemeral_events
            .entry(sid.clone())
            .or_default()
            .push(record.clone());
        let prior_node_count = tree.nodes().len();
        let folded_node_id = tree
            .apply_persisted_record(&record)
            .expect("persisted record passed append-time validation");
        let selected_head_id = tree.head();
        self.loaded_tool_call_ids
            .extend_nodes(tree.nodes().iter_from(prior_node_count));
        if matches!(&record.event, Event::AgentStarted(_)) {
            self.created_agents.insert(sid.clone());
        }
        Ok(AgentAppendOutcome {
            observation_id: record.observation_id,
            seq: next_seq,
            folded_node_id,
            selected_head_id,
        })
    }

    fn append_managed_agent_event(
        &mut self,
        agent_id: AgentId,
        source: Option<PersistedEventSource>,
        mut parent: AgentEventParent,
        event: Event,
        recorded_at: UnixMicros,
        observation_id: tau_proto::ObservationId,
    ) -> Result<AgentAppendOutcome, AgentStoreError> {
        let lease =
            self.persistence_leases
                .get(&agent_id)
                .cloned()
                .ok_or(AgentStoreError::Persistence(
                    PersistenceAdmissionError::NotPrepared,
                ))?;
        let count = if matches!(event, Event::ToolOutputUpdated(_)) {
            lease.try_reserve_tool_output_frame()
        } else {
            lease.try_reserve_frame()
        }
        .map_err(AgentStoreError::Persistence)?;
        let projection =
            self.managed_projections
                .get(&agent_id)
                .ok_or(AgentStoreError::Persistence(
                    PersistenceAdmissionError::NotPrepared,
                ))?;
        if parent == AgentEventParent::InheritHead
            && let Event::ProviderResponseFinished(response) = &event
            && let Some(through) = projection
                .tree
                .marked_inference_through(&response.agent_prompt_id)
        {
            parent = AgentEventParent::from_head(through);
        }
        if matches!(event, Event::AgentStarted(_)) && projection.tree.next_event_seq().get() != 0 {
            return Err(AgentStoreError::InvalidEvent {
                source: AgentEventValidationError::new(
                    "AgentStarted is only valid as the first journal record",
                ),
            });
        }
        let next_seq = projection.tree.next_event_seq();
        let record = PersistedAgentEvent {
            trace_origin: self.trace_origin.clone(),
            observation_id,
            seq: next_seq,
            source,
            fold_semantics: AgentJournalFoldSemantics::for_new_event(&event),
            event,
            parent,
            recorded_at,
        };
        let serialization_charge = fold_memory::serialization_scratch(&record.event);
        let reservation = count
            .reserve_bytes(RetentionCharge {
                replacement: serialization_charge,
                ..Default::default()
            })
            .map_err(AgentStoreError::Persistence)?;
        let journal_path = self.agent_dir(agent_id.as_str()).join("events.cbor");
        let measured = encoded_size_with_limit(&record, MAX_RECORD_BYTES).ok_or_else(|| {
            AgentStoreError::RecordTooLarge {
                path: journal_path.clone(),
                record_length: MAX_RECORD_BYTES + 1,
                maximum: MAX_RECORD_BYTES,
            }
        })? as usize;
        let validation_charge = fold_memory::validation_scratch(&record.event)
            .saturating_add(projection.tree.validation_allocation_charge(&record.event))
            .max(serialization_charge);
        let summary_name_bytes = match &record.event {
            Event::AgentStarted(started) => started
                .display_name
                .as_ref()
                .filter(|name| !name.trim().is_empty())
                .map_or_else(
                    || {
                        projection
                            .summary
                            .display_name
                            .as_ref()
                            .map_or(0, String::len)
                    },
                    String::len,
                ),
            Event::AgentDisplayNameSet(set) => set.display_name.len(),
            _ => projection
                .summary
                .display_name
                .as_ref()
                .map_or(0, String::len),
        };
        let fold_charge = projection
            .tree
            .fold_allocation_charge(&record)
            .saturating_add(projection.history.append_allocation_charge(&record))
            .saturating_add(
                self.loaded_tool_call_ids
                    .append_allocation_charge(&record.event),
            )
            .saturating_add(summary_name_bytes.saturating_mul(2))
            .saturating_add(fold_memory::owned_value(&projection.summary).saturating_mul(2));
        let charge = RetentionCharge {
            frame: measured.saturating_add(8),
            replacement: validation_charge.saturating_add(fold_charge),
            checkpoint: (64 * 1024usize)
                .saturating_add(size_of::<AgentSummary>())
                .saturating_add(summary_name_bytes),
            projections: 0,
        };
        let reservation = reservation
            .extend_to(charge)
            .map_err(AgentStoreError::Persistence)?;
        let projection = self
            .managed_projections
            .get_mut(&agent_id)
            .expect("managed projection remains installed");
        let ManagedAgentProjection {
            origin,
            tree,
            summary,
            history,
        } = projection;
        let prior_node_count = tree.nodes().len();
        let validated = tree
            .prevalidate_persisted_record(record)
            .map_err(|source| AgentStoreError::InvalidEvent { source })?;
        let record = validated.record();
        let mut payload = Vec::with_capacity(measured);
        ciborium::into_writer(record, &mut payload).map_err(|source| AgentStoreError::Encode {
            path: journal_path,
            source,
        })?;
        let mut next_summary = summary.clone();
        next_summary.apply(record);
        let checkpoint = AgentCheckpointCandidate {
            agent_id: agent_id.clone(),
            summary: next_summary.clone(),
            next_seq: next_seq.next(),
        };
        let staged = if *origin == AgentJournalOrigin::ReservedNew
            && matches!(record.event, Event::AgentStarted(_))
        {
            StagedFrame::first_agent(&lease, record, payload, Some(checkpoint))
                .map_err(AgentStoreError::Persistence)?
        } else {
            StagedFrame::ordinary(payload, Some(checkpoint))
        };
        reservation
            .commit_fold(staged, || {
                let (tree, folded_node_id, record) = AgentTree::apply_prevalidated(validated);
                *summary = next_summary;
                history.push(record, measured);
                self.loaded_tool_call_ids
                    .extend_nodes(tree.nodes().iter_from(prior_node_count));
                AgentAppendOutcome {
                    observation_id,
                    seq: next_seq,
                    folded_node_id,
                    selected_head_id: tree.head(),
                }
            })
            .map_err(AgentStoreError::Persistence)
    }

    /// Append one message fact before any semantic projection consumes it.
    ///
    /// Unlike [`Self::append_agent_event_at`], this path performs no transcript
    /// validation before append. The exact fact becomes the canonical record
    /// first; only afterward does the deterministic post-commit consumer derive
    /// a transcript node (or skip an unprojectable fact), so projection cannot
    /// veto or replace the record.
    ///
    /// # Errors
    ///
    /// Returns [`AgentStoreError`] when `event` is not a `message.*` fact, the
    /// target agent id is invalid, the fact's target differs from the selected
    /// journal owner, or the selected durable or memory-only stream cannot
    /// append the record. A durable frame failure returns its original error
    /// after rollback; rollback uncertainty poisons only that journal
    /// before any later append can reopen it.
    pub fn append_agent_message_fact_at(
        &mut self,
        agent_id: &str,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<AgentAppendOutcome, AgentStoreError> {
        self.require_mutation_authority()?;
        if event.name().category() != &tau_proto::EventCategory::Message {
            return Err(AgentStoreError::UnsupportedRawEvent {
                event_name: event.name(),
            });
        }
        let aid = parse_agent_id_for_store(agent_id)?;
        let claimed_agent_id = event.message_agent_target().cloned();
        if claimed_agent_id.as_ref().map(MessageAgentTarget::as_str) != Some(aid.as_str()) {
            return Err(AgentStoreError::MessageFactTargetMismatch {
                journal_agent_id: aid,
                claimed_agent_id,
            });
        }
        let persistence = self.agent_persistence(agent_id);
        #[cfg(any(test, feature = "test-persistence"))]
        if persistence.is_durable()
            && self.fixture_auto_prepare
            && !self.persistence_leases.contains_key(&aid)
        {
            self.prepare_fixture_agent(&aid)?;
        }
        if persistence.is_durable() {
            let outcome = self.append_managed_message_fact(aid, source, event, recorded_at)?;
            #[cfg(any(test, feature = "test-persistence"))]
            self.wait_for_fixture_durability()?;
            return Ok(outcome);
        }
        let tree = self
            .agents
            .entry(aid.clone())
            .or_insert_with(|| AgentTree::from_events(aid.clone(), &[]));
        let seq = tree.next_event_seq();
        let record = PersistedAgentEvent {
            trace_origin: self.trace_origin.clone(),
            observation_id: tau_proto::ObservationId::random(),
            seq,
            source,
            event: event.clone(),
            parent: AgentEventParent::InheritHead,
            fold_semantics: AgentJournalFoldSemantics::CommitOrder,
            recorded_at,
        };
        self.ephemeral_events
            .entry(aid.clone())
            .or_default()
            .push(record.clone());
        let folded_node_id = tree
            .apply_persisted_record(&record)
            .expect("canonical raw fact matches its journal owner and sequence");
        let selected_head_id = tree.head();
        Ok(AgentAppendOutcome {
            observation_id: record.observation_id,
            seq,
            folded_node_id,
            selected_head_id,
        })
    }

    fn append_managed_message_fact(
        &mut self,
        agent_id: AgentId,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<AgentAppendOutcome, AgentStoreError> {
        self.append_managed_agent_event(
            agent_id,
            source,
            AgentEventParent::InheritHead,
            event,
            recorded_at,
            tau_proto::ObservationId::random(),
        )
    }

    /// Validates one prospective event against the currently retained agent
    /// transcript without appending or folding it.
    ///
    /// The harness uses this to turn typed-media quota failures into an
    /// ordinary terminal tool error before publishing a generic success
    /// projection.
    pub fn validate_agent_event_at(
        &mut self,
        agent_id: &str,
        source: Option<PersistedEventSource>,
        parent: AgentEventParent,
        event: &Event,
        recorded_at: UnixMicros,
    ) -> Result<(), AgentStoreError> {
        let sid = parse_agent_id_for_store(agent_id)?;
        if let Some(projection) = self.managed_projections.get(&sid) {
            projection
                .tree
                .validate_event_at(parent, event)
                .map_err(|source| AgentStoreError::InvalidEvent { source })?;
            let prospective_record = PersistedAgentEvent {
                trace_origin: self.trace_origin.clone(),
                observation_id: tau_proto::ObservationId::random(),
                seq: projection.tree.next_event_seq(),
                source,
                event: event.clone(),
                parent,
                fold_semantics: AgentJournalFoldSemantics::for_new_event(event),
                recorded_at,
            };
            let length = encoded_size_with_limit(&prospective_record, MAX_RECORD_BYTES)
                .ok_or_else(|| AgentStoreError::RecordTooLarge {
                    path: self.agent_dir(agent_id).join("events.cbor"),
                    record_length: MAX_RECORD_BYTES + 1,
                    maximum: MAX_RECORD_BYTES,
                })?;
            return validate_record_length(&self.agent_dir(agent_id).join("events.cbor"), length);
        }
        self.load_agent_if_needed(agent_id)?;
        let tree = self
            .agents
            .entry(sid.clone())
            .or_insert_with(|| AgentTree::from_events(sid, &[]));
        tree.validate_event_at(parent, event)
            .map_err(|source| AgentStoreError::InvalidEvent { source })?;
        let prospective_record = PersistedAgentEvent {
            trace_origin: self.trace_origin.clone(),
            observation_id: tau_proto::ObservationId::random(),
            seq: tree.next_event_seq(),
            source,
            event: event.clone(),
            parent,
            fold_semantics: AgentJournalFoldSemantics::for_new_event(event),
            recorded_at,
        };
        let mut encoded = Vec::new();
        ciborium::into_writer(&prospective_record, &mut encoded).map_err(|source| {
            AgentStoreError::Encode {
                path: self.agent_dir(agent_id).join("events.cbor"),
                source,
            }
        })?;
        validate_record_length(
            &self.agent_dir(agent_id).join("events.cbor"),
            encoded.len() as u64,
        )
    }

    /// Returns complete accepted events from a prepared managed or memory-only
    /// cache, or reads the journal when no prepared projection exists.
    ///
    /// An evicted managed cache returns [`AgentStoreError::HistoryNotResident`]
    /// rather than a partial suffix or a synchronous filesystem fallback. Its
    /// lifecycle owner must prefetch and install the complete history first.
    pub fn agent_events(
        &self,
        agent_id: &str,
    ) -> Result<Vec<PersistedAgentEvent>, AgentStoreError> {
        self.agent_event_history(agent_id)
            .map(AgentEventHistory::into_owned)
    }

    /// Like [Self::agent_events], borrowing all resident records across pages.
    /// Only unprepared disk reads return owned records.
    pub fn agent_event_history(
        &self,
        agent_id: &str,
    ) -> Result<AgentEventHistory<'_>, AgentStoreError> {
        let parsed_agent_id =
            AgentId::parse(agent_id).map_err(|source| AgentStoreError::InvalidAgentId {
                agent_id: agent_id.to_owned(),
                source,
            })?;
        if self.agent_is_memory_only(&parsed_agent_id) {
            let events = self
                .ephemeral_events
                .get(&parsed_agent_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            AgentTree::try_from_events(parsed_agent_id, events)
                .map_err(|source| AgentStoreError::InvalidEvent { source })?;
            return Ok(AgentEventHistory(Records::Contiguous(Cow::Borrowed(
                events,
            ))));
        }
        if let Some(projection) = self.managed_projections.get(&parsed_agent_id) {
            if projection.history.first_resident_seq != 0 {
                return Err(AgentStoreError::HistoryNotResident {
                    agent_id: parsed_agent_id,
                });
            }
            return Ok(AgentEventHistory(Records::Managed(
                &projection.history.records,
            )));
        }
        self.agent_identity_probe(&parsed_agent_id)
            .read(None)
            .map(|records| AgentEventHistory(Records::Contiguous(Cow::Owned(records))))
    }

    /// Returns the first start role known to this store without reading a
    /// journal.
    #[must_use]
    pub fn loaded_agent_started_role(&self, agent_id: &AgentId) -> Option<&str> {
        if let Some(projection) = self.managed_projections.get(agent_id) {
            return projection.history.first_started_role.as_deref();
        }
        if let Some(facts) = self.retired_agents.get(agent_id) {
            return facts.first_started_role.as_deref();
        }
        self.ephemeral_events
            .get(agent_id)?
            .iter()
            .find_map(|record| {
                let Event::AgentStarted(started) = &record.event else {
                    return None;
                };
                Some(started.role.as_str())
            })
    }

    /// Returns the role from the first creation event while avoiding a clone of
    /// an already-retained durable history.
    pub fn agent_started_role(&self, agent_id: &str) -> Result<Option<String>, AgentStoreError> {
        let parsed_agent_id = parse_agent_id_for_store(agent_id)?;
        if !self.agent_is_memory_only(&parsed_agent_id)
            && let Some(projection) = self.managed_projections.get(&parsed_agent_id)
        {
            return Ok(projection.history.first_started_role.clone());
        }
        if let Some(facts) = self.retired_agents.get(&parsed_agent_id) {
            return Ok(facts.first_started_role.clone());
        }
        self.agent_events(agent_id).map(|events| {
            events.into_iter().find_map(|record| {
                let Event::AgentStarted(started) = record.event else {
                    return None;
                };
                Some(started.role)
            })
        })
    }

    /// Returns the per-agent storage root this store is rooted at
    /// (typically `<state_dir>/agents/`).
    #[must_use]
    pub fn agents_dir(&self) -> &Path {
        &self.agents_dir
    }

    /// Returns one agent tree if it exists, loading a persisted log
    /// on demand.
    pub fn load_agent(&mut self, agent_id: &str) -> Result<Option<&AgentTree>, AgentStoreError> {
        if self.persistence_owner.is_some() {
            let parsed = parse_agent_id_for_store(agent_id)?;
            if !self.managed_projections.contains_key(&parsed) {
                if self.agent_is_memory_only(&parsed) {
                    return Ok(self.agents.get(&parsed));
                }
                match self.prepare_existing_agent(agent_id) {
                    Ok(()) => {}
                    Err(AgentStoreError::Persistence(
                        PersistenceAdmissionError::StreamNotFound,
                    )) => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
            return Ok(self
                .managed_projections
                .get(&parsed)
                .map(|projection| &projection.tree));
        }
        self.load_agent_if_needed(agent_id)?;
        let Ok(agent_id) = AgentId::parse(agent_id) else {
            return Ok(None);
        };
        Ok(self.agents.get(&agent_id))
    }

    /// Acquires the agent writer lock, repairs an incomplete EOF crash tail
    /// when present, and returns the folded tree.
    /// Memory-only agents return their live tree without journal I/O.
    ///
    /// # Errors
    ///
    /// Returns [`AgentStoreError`] for invalid ids, lock or journal I/O
    /// failure, a complete invalid frame, or inability to truncate an
    /// incomplete EOF crash tail.
    pub fn lock_and_recover_agent(
        &mut self,
        agent_id: &str,
    ) -> Result<Option<&AgentTree>, AgentStoreError> {
        self.require_mutation_authority()?;
        let parsed = parse_agent_id_for_store(agent_id)?;
        if self.persistence_owner.is_some() {
            if self.agent_is_memory_only(&parsed) && !self.managed_projections.contains_key(&parsed)
            {
                return Ok(self.agents.get(&parsed));
            }
            self.prepare_existing_agent(agent_id)?;
            return Ok(self
                .managed_projections
                .get(&parsed)
                .map(|projection| &projection.tree));
        }
        Ok(self.agents.get(&parsed))
    }

    /// Returns one already-loaded agent tree if it exists.
    #[must_use]
    pub fn agent(&self, agent_id: &str) -> Option<&AgentTree> {
        let Ok(agent_id) = AgentId::parse(agent_id) else {
            return None;
        };
        self.managed_projections
            .get(&agent_id)
            .map(|projection| &projection.tree)
            .or_else(|| self.agents.get(&agent_id))
    }

    /// Call [AgentTree::pack_idle_slice] after the caller checks quiescence.
    /// Returns None also when the tree is no longer loaded.
    pub fn pack_idle_slice(
        &mut self,
        agent_id: &AgentId,
        start: usize,
        provenance: fn(&[tau_proto::ToolResultItem]) -> bool,
    ) -> Option<usize> {
        self.managed_projections
            .get_mut(agent_id)
            .map(|projection| &mut projection.tree)
            .or_else(|| self.agents.get_mut(agent_id))?
            .pack_idle_slice(start, provenance)
    }

    /// Attach runtime receipt ownership to an already-committed review source.
    /// This survives wake retirement but is never written to durable history.
    pub fn retain_peer_review_receipt(
        &mut self,
        agent_id: &AgentId,
        seq: crate::PersistedAgentEventSeq,
        received_at: std::time::Instant,
    ) {
        let tree = self
            .managed_projections
            .get_mut(agent_id)
            .map(|projection| &mut projection.tree)
            .or_else(|| self.agents.get_mut(agent_id));
        if let Some(tree) = tree {
            tree.retain_peer_review_receipt(seq, received_at);
        }
    }

    /// Returns all known agents.
    #[must_use]
    pub fn agents(&self) -> Vec<&AgentTree> {
        Self::loaded_trees(&self.managed_projections, &self.agents).collect()
    }

    /// Returns the exact provider-visible tool-call identities reserved by
    /// loaded and retired trees.
    ///
    /// This runtime-only projection is seeded by replay and updated by the same
    /// accepted folds as [`Self::agents`].
    #[must_use]
    pub fn loaded_tool_call_ids(&self) -> &std::collections::BTreeSet<tau_proto::ToolCallId> {
        self.loaded_tool_call_ids.ids()
    }

    /// Returns exact loaded-id index mutation and node-work counters for tests.
    #[cfg(test)]
    pub(crate) fn loaded_tool_call_id_index_counters(&self) -> (usize, usize) {
        self.loaded_tool_call_ids.counters()
    }

    /// Appends the content-free fact that a human interacted with an agent.
    pub fn record_agent_user_interaction(&mut self, agent_id: &str) -> Result<(), AgentStoreError> {
        let aid = parse_agent_id_for_store(agent_id)?;
        self.append_agent_event(
            agent_id,
            None,
            Event::AgentUserInteractionRecorded(tau_proto::AgentUserInteractionRecorded {
                agent_id: aid,
            }),
        )
        .map(|_| ())
    }
}

/// Returns the permanent retired-ID tombstone path for one agent.
#[must_use]
pub fn retired_agent_tombstone(agents_dir: &Path, agent_id: &AgentId) -> PathBuf {
    retired_agents_dir(agents_dir).join(agent_id.as_str())
}

/// Returns the private directory that permanently reserves retired agent IDs.
#[must_use]
pub fn retired_agents_dir(agents_dir: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(
        agents_dir
            .file_name()
            .unwrap_or_else(|| OsStr::new("agents")),
    );
    name.push(".retired");
    agents_dir.with_file_name(name)
}

fn path_reserves_id(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn agent_path_reserves_id(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => path_reserves_id(&path.join("events.cbor")),
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Best-effort check whether an agent's lock is currently held.
pub fn agent_is_locked(agents_dir: &Path, agent_id: &str) -> io::Result<bool> {
    let agent_id = AgentId::parse(agent_id)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let lock_path = agents_dir.join(agent_id.as_str()).join("lock");
    let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => {
            let _ = FileExt::unlock(&file);
            Ok(false)
        }
        Err(_) => Ok(true),
    }
}

fn validate_record_length(path: &Path, record_length: u64) -> Result<(), AgentStoreError> {
    if MAX_RECORD_BYTES < record_length {
        Err(AgentStoreError::RecordTooLarge {
            path: path.to_path_buf(),
            record_length,
            maximum: MAX_RECORD_BYTES,
        })
    } else {
        Ok(())
    }
}

/// Strict lockless history validation for an off-loop routing lookup.
pub struct AgentIdentityProbe {
    /// Requested journal identity.
    id: AgentId,
    /// Exact captured events file.
    path: PathBuf,
    /// Same read authorization as `AgentStore::agent_events`.
    owner: Option<Arc<SemanticPersistenceOwner>>,
}

struct ProbeBudget {
    /// Remaining payload bytes, excluding the fixed eight-byte headers.
    bytes: u64,
    /// Remaining frames, including zero-byte frames.
    records: usize,
}

impl AgentIdentityProbe {
    /// Return the first creation occurrence if strict replay succeeds. As with
    /// `agent_has_committed_identity`, unreadable or unauthorized is unknown.
    /// Only exhaustion of our independent input budget is inconclusive.
    pub fn resolve(self) -> Result<Option<tau_proto::ObservationId>, AgentStoreError> {
        self.resolve_with_budget(ProbeBudget {
            bytes: 64 * 1024 * 1024,
            records: 4096,
        })
    }

    fn resolve_with_budget(
        &self,
        budget: ProbeBudget,
    ) -> Result<Option<tau_proto::ObservationId>, AgentStoreError> {
        match self.read(Some(budget)) {
            Err(AgentStoreError::IdentityProbeLimit) => Err(AgentStoreError::IdentityProbeLimit),
            Ok(events) if records_begin_with_creation(&self.id, &events) => {
                Ok(Some(events[0].observation_id))
            }
            _ => Ok(None),
        }
    }

    fn read(
        &self,
        budget: Option<ProbeBudget>,
    ) -> Result<Vec<PersistedAgentEvent>, AgentStoreError> {
        let events = load_agent_events_with_budget(&self.path, budget)?;
        if let Some(owner) = &self.owner {
            owner
                .authorize_agent_records(&self.id, &events)
                .map_err(|source| AgentStoreError::Read {
                    path: self.path.clone(),
                    source,
                })?;
        }
        AgentTree::try_from_events(self.id.clone(), &events)
            .map_err(|source| AgentStoreError::InvalidEvent { source })?;
        Ok(events)
    }
}

fn load_agent_events(path: &Path) -> Result<Vec<PersistedAgentEvent>, AgentStoreError> {
    load_agent_events_with_budget(path, None)
}

fn load_agent_events_with_budget(
    path: &Path,
    budget: Option<ProbeBudget>,
) -> Result<Vec<PersistedAgentEvent>, AgentStoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    crate::semantic_persistence::admit_read_only_agent_journal(path).map_err(|source| {
        AgentStoreError::Read {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let mut events = Vec::new();
    read_cbor_records(path, budget, |record: PersistedAgentEvent| {
        events.push(record);
    })?;
    for (idx, record) in events.iter().enumerate() {
        let expected = PersistedAgentEventSeq::new(idx as u64);
        if record.seq != expected {
            return Err(AgentStoreError::InvalidSequence {
                path: path.to_path_buf(),
                expected,
                actual: record.seq,
            });
        }
    }
    Ok(events)
}

fn records_begin_with_creation(agent_id: &AgentId, events: &[PersistedAgentEvent]) -> bool {
    matches!(
        events.first().map(|record| &record.event),
        Some(Event::AgentStarted(started)) if &started.agent_id == agent_id
    )
}

fn agent_creation_facts_from_record(
    agent_id: &AgentId,
    record: &PersistedAgentEvent,
    display_name: Option<String>,
    bytes_read: u64,
) -> AgentCreationFacts {
    let valid = record.seq == PersistedAgentEventSeq::new(0)
        && records_begin_with_creation(agent_id, std::slice::from_ref(record))
        && AgentTree::try_from_events(agent_id.clone(), std::slice::from_ref(record)).is_ok();
    let Event::AgentStarted(started) = &record.event else {
        return AgentCreationFacts::Invalid { bytes_read };
    };
    if !valid {
        return AgentCreationFacts::Invalid { bytes_read };
    }
    AgentCreationFacts::Available {
        started_at: (record.recorded_at.get() != 0).then_some(record.recorded_at),
        parent_agent: started.parent_agent.clone(),
        role: started.role.clone(),
        display_name,
        bytes_read,
    }
}

fn managed_agent_encoded_event_bytes(events: &[PersistedAgentEvent]) -> usize {
    events.iter().fold(0_usize, |total, record| {
        total.saturating_add(
            encoded_size_with_limit(record, MAX_RECORD_BYTES).unwrap_or(MAX_RECORD_BYTES) as usize,
        )
    })
}

fn read_cbor_records<T, F>(
    path: &Path,
    mut budget: Option<ProbeBudget>,
    mut handle: F,
) -> Result<(), AgentStoreError>
where
    T: for<'de> Deserialize<'de>,
    F: FnMut(T),
{
    let mut file = File::open(path).map_err(|source| AgentStoreError::Open {
        path: path.to_path_buf(),
        source,
    })?;
    loop {
        let Some(record_length) =
            crate::record_log::read_record_length(&mut file).map_err(|source| {
                AgentStoreError::Read {
                    path: path.to_path_buf(),
                    source,
                }
            })?
        else {
            return Ok(());
        };
        if MAX_RECORD_BYTES < record_length {
            return Err(AgentStoreError::Read {
                path: path.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "record length {record_length} exceeds maximum {MAX_RECORD_BYTES} \
                         (likely a corrupt or torn write)"
                    ),
                ),
            });
        }

        if let Some(remaining) = &mut budget {
            if remaining.records == 0 || record_length > remaining.bytes {
                return Err(AgentStoreError::IdentityProbeLimit);
            }
            remaining.records -= 1;
            remaining.bytes -= record_length;
        }
        let mut record_bytes = vec![0_u8; record_length as usize];
        file.read_exact(&mut record_bytes)
            .map_err(|source| AgentStoreError::Read {
                path: path.to_path_buf(),
                source,
            })?;
        let mut cursor = io::Cursor::new(record_bytes.as_slice());
        let record: T =
            ciborium::from_reader(&mut cursor).map_err(|source| AgentStoreError::Decode {
                path: path.to_path_buf(),
                source,
            })?;
        if cursor.position() != record_length {
            return Err(AgentStoreError::Read {
                path: path.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record payload contains trailing bytes",
                ),
            });
        }
        handle(record);
    }
}
