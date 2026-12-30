//! Session event store for loaded-agent and fallback message facts.
//!
//! Durable sessions are append-only event containers. Their folded view tracks
//! membership while retaining unrouteable message facts in the same journal.
//! Ephemeral sessions keep both records and the folded membership view in
//! memory only. Session-ephemeral harnesses retain durable agent transcripts;
//! memory-only harnesses pair this store with a process-local
//! [`crate::AgentStore`].

use std::collections as path_std_collections;

#[cfg(test)]
mod tests;

mod event_history;
use event_history::EventHistory;
mod peer_lane_store;
#[cfg(test)]
mod record_bound_tests;
mod retention;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
pub use retention::SessionRetentionReferences;
use serde::{Deserialize, Serialize};
use tau_proto::{AgentId, Event, SessionId, UnixMicros};

use crate::record_log::{MAX_RECORD_BYTES, encoded_size_with_limit};
use crate::semantic_persistence::{RetentionCharge, StagedFrame, fold_memory};
use crate::session::{PersistedEventSource, SessionMeta};
use crate::{
    PersistenceAdmissionError, PersistenceLease, SemanticPersistenceOwner, SessionPreparationMode,
};

static META_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Persistence policy for session events and sidecar state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SessionPersistenceMode {
    /// Write session events, metadata, and locks under the sessions root.
    #[default]
    Durable,
    /// Keep session events in memory only and never create session files.
    Ephemeral,
}

impl SessionPersistenceMode {
    /// Returns true when session events and sidecars should be written to disk.
    #[must_use]
    pub const fn is_durable(self) -> bool {
        matches!(self, Self::Durable)
    }

    /// Returns true when session events should remain process-local only.
    #[must_use]
    pub const fn is_ephemeral(self) -> bool {
        matches!(self, Self::Ephemeral)
    }
}

/// Monotonic sequence number in one session-event sequence domain.
///
/// Ordinary records use their zero-based position in a session's logical
/// ordinary stream, persisted as `events.cbor` only in durable mode. Restore
/// records independently use their position in the logical restore stream,
/// persisted as `restore-events.cbor` only in durable mode. A durable session's
/// memory-only ephemeral-agent membership overlay uses a third zero-based
/// process-local domain. These domains are not comparable to one another, the
/// harness runtime event sequence, or [`crate::PersistedAgentEventSeq`]. Stored
/// values provide corruption detection; ordering remains defined by position
/// within the corresponding stream.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PersistedSessionEventSeq(u64);

impl PersistedSessionEventSeq {
    /// Creates a sequence value from its raw integer representation.
    #[must_use]
    pub fn new(v: u64) -> Self {
        Self(v)
    }

    /// Returns the raw integer representation.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }

    /// Returns the next value in the same session-event sequence domain.
    #[must_use]
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl std::fmt::Display for PersistedSessionEventSeq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Errors returned by append-only durable stores.
#[derive(Debug)]
pub enum SessionStoreError {
    /// Bounded semantic persistence admission or lifecycle failure.
    Persistence(PersistenceAdmissionError),
    /// Failed to create a store directory.
    CreateParentDirectory { path: PathBuf, source: io::Error },
    /// Failed to open a store file.
    Open { path: PathBuf, source: io::Error },
    /// Failed to read a store file.
    Read { path: PathBuf, source: io::Error },
    /// Failed to write a store file.
    Write { path: PathBuf, source: io::Error },
    /// Failed to decode a CBOR record.
    Decode {
        path: PathBuf,
        source: tau_proto::DecodeError,
    },
    /// Failed to encode a CBOR record.
    Encode {
        path: PathBuf,
        source: tau_proto::EncodeError,
    },
    /// Encoded record exceeded the loader's matching allocation bound.
    RecordTooLarge {
        /// Journal selected by the append caller.
        path: PathBuf,
        /// Encoded CBOR payload length.
        record_length: u64,
        /// Maximum payload length accepted by journal readers.
        maximum: u64,
    },
    /// Another process holds the exclusive lock for this object.
    Locked { path: PathBuf, holder: String },
    /// A requested persisted session does not exist.
    SessionNotFound {
        /// Requested persisted session identity.
        session_id: SessionId,
    },
    /// A session directory could not be converted to UTF-8.
    InvalidSessionDir { path: PathBuf },
    /// A session id is not safe to use as one store directory name.
    InvalidSessionId { session_id: String, message: String },
    /// The event is not an accepted session membership or fallback fact.
    InvalidEvent { message: String },
    /// A persisted record sequence does not match its position in the log.
    InvalidSequence {
        path: PathBuf,
        expected: PersistedSessionEventSeq,
        actual: PersistedSessionEventSeq,
    },
}

impl fmt::Display for SessionStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Persistence(source) => write!(f, "{source}"),
            Self::CreateParentDirectory { path, source } => write!(
                f,
                "failed to create parent directory for session store {}: {source}",
                path.display()
            ),
            Self::Open { path, source } => write!(
                f,
                "failed to open session store {}: {source}",
                path.display()
            ),
            Self::Read { path, source } => write!(
                f,
                "failed to read session store {}: {source}",
                path.display()
            ),
            Self::Write { path, source } => write!(
                f,
                "failed to write session store {}: {source}",
                path.display()
            ),
            Self::Decode { path, source } => write!(
                f,
                "failed to decode session store record from {}: {source}",
                path.display()
            ),
            Self::Encode { path, source } => write!(
                f,
                "failed to encode session store record for {}: {source}",
                path.display()
            ),
            Self::RecordTooLarge {
                path,
                record_length,
                maximum,
            } => write!(
                f,
                "session store record for {} is {record_length} bytes; maximum is {maximum}",
                path.display()
            ),
            Self::Locked { path, holder } => write!(
                f,
                "session lock at {} held by another process ({})",
                path.display(),
                holder.trim()
            ),
            Self::SessionNotFound { session_id } => {
                write!(f, "persisted session `{session_id}` no longer exists")
            }
            Self::InvalidSessionDir { path } => write!(
                f,
                "invalid session directory name (non-utf8): {}",
                path.display()
            ),
            Self::InvalidSessionId {
                session_id,
                message,
            } => write!(f, "invalid session id `{session_id}`: {message}"),
            Self::InvalidEvent { message } => {
                write!(f, "invalid session event: {message}")
            }
            Self::InvalidSequence {
                path,
                expected,
                actual,
            } => write!(
                f,
                "invalid session event sequence in {}: expected {expected}, got {actual}",
                path.display()
            ),
        }
    }
}

impl Error for SessionStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Persistence(source) => Some(source),
            Self::CreateParentDirectory { source, .. }
            | Self::Open { source, .. }
            | Self::Read { source, .. }
            | Self::Write { source, .. } => Some(source),
            Self::Decode { source, .. } => Some(source),
            Self::Encode { source, .. } => Some(source),
            Self::RecordTooLarge { .. }
            | Self::Locked { .. }
            | Self::SessionNotFound { .. }
            | Self::InvalidSessionDir { .. }
            | Self::InvalidSessionId { .. }
            | Self::InvalidEvent { .. }
            | Self::InvalidSequence { .. } => None,
        }
    }
}

/// Result of one session event append.
#[derive(Clone, Debug)]
pub struct AppendOutcome {
    /// Sequence assigned within the selected durable or process-local domain.
    pub seq: PersistedSessionEventSeq,
    /// Session events never fold transcript nodes.
    pub folded_node_id: Option<tau_proto::NodeId>,
}

/// One durable or process-local session-owned fact.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedSessionEvent {
    /// Sequence within this record's ordinary, restore, or overlay stream.
    ///
    /// Durable records persist this value to catch reordered, duplicated, or
    /// spliced logs. Ephemeral-agent overlay records use the same positional
    /// check in their independent memory-only stream.
    pub seq: PersistedSessionEventSeq,
    /// Typed publisher provenance, when known.
    pub source: Option<PersistedEventSource>,
    /// Membership/fallback fact for an ordinary stream, or an execution fact
    /// for a restore stream.
    #[serde(deserialize_with = "crate::journal_event::deserialize")]
    pub event: Event,
    /// Wall-clock micros since UNIX epoch when the event was appended.
    #[serde(default)]
    pub recorded_at: UnixMicros,
}

/// Folded membership view for one session.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMembership {
    /// Optional immutable identity, retained independently of runtime
    /// readiness.
    main_agent_id: Option<AgentId>,
    session_id: SessionId,
    loaded_agents: HashSet<AgentId>,
    /// Latest assigned stable resource records; clearing forgets the exact key.
    channel_routes: Vec<tau_proto::channel_route::SessionChannelRouteChanged>,
    /// Outstanding local offers and acceptances, independent of agent branches.
    peer_consents: Vec<tau_proto::peer_consent::PeerConsent>,
    /// Exact remote source assignments, independent or connection-bound.
    peer_lanes: Vec<tau_proto::peer_lane::PeerLane>,
    next_event_seq: PersistedSessionEventSeq,
}

impl SessionMembership {
    /// Builds membership from a contiguous window of durable session facts.
    /// A `New` binding exposes only its runtime suffix, so the first sequence
    /// number may be nonzero.
    ///
    /// # Panics
    ///
    /// Panics on gaps, duplicate sequences, or invalid membership or
    /// fallback facts for `session_id`. [`SessionStore`] uses the fallible
    /// replay path when loading durable state from disk.
    #[must_use]
    pub fn from_events(session_id: SessionId, events: &[PersistedSessionEvent]) -> Self {
        let start = events
            .first()
            .map_or_else(Default::default, |record| record.seq);
        Self::try_from_window(session_id, events, start).expect("validated session events")
    }

    pub(crate) fn try_from_events(
        session_id: SessionId,
        events: &[PersistedSessionEvent],
    ) -> Result<Self, SessionStoreError> {
        Self::try_from_window(session_id, events, PersistedSessionEventSeq::new(0))
    }

    fn try_from_window(
        session_id: SessionId,
        events: &[PersistedSessionEvent],
        start: PersistedSessionEventSeq,
    ) -> Result<Self, SessionStoreError> {
        let mut tree = Self {
            main_agent_id: None,
            session_id: session_id.clone(),
            loaded_agents: HashSet::new(),
            channel_routes: Vec::new(),
            peer_consents: Vec::new(),
            peer_lanes: Vec::new(),
            next_event_seq: start,
        };
        for record in events {
            if record.seq != tree.next_event_seq {
                return Err(SessionStoreError::InvalidEvent {
                    message: format!(
                        "expected session sequence {}, got {}",
                        tree.next_event_seq, record.seq
                    ),
                });
            }
            validate_session_event(session_id.as_str(), &record.event)?;
            tree.validate_transition(&record.event)?;
            tree.apply_event(&record.event);
            tree.next_event_seq = record.seq.next();
        }
        Ok(tree)
    }

    /// Returns the session identifier.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Returns the retained session main identity, including while unavailable.
    #[must_use]
    pub fn main_agent_id(&self) -> Option<&AgentId> {
        self.main_agent_id.as_ref()
    }

    /// Latest stable route assignments, folded independently of any agent
    /// branch.
    pub fn channel_routes(&self) -> &[tau_proto::channel_route::SessionChannelRouteChanged] {
        &self.channel_routes
    }

    /// Returns local decisions only. Callers must consult the remote owner
    /// before admitting any operation, including after a cold restart.
    pub fn peer_consents(&self) -> &[tau_proto::peer_consent::PeerConsent] {
        &self.peer_consents
    }

    /// Returns true when `agent_id` is currently loaded in this session.
    #[must_use]
    pub fn contains_agent(&self, agent_id: &AgentId) -> bool {
        self.loaded_agents.contains(agent_id)
    }

    /// Returns currently loaded agents in this session.
    #[must_use]
    pub fn loaded_agents(&self) -> Vec<&AgentId> {
        let mut agents: Vec<_> = self.loaded_agents.iter().collect();
        agents.sort();
        agents
    }

    /// Applies a validated process-local ephemeral membership overlay.
    ///
    /// Overlay records do not advance the durable sequence cursor. They exist
    /// only to reconstruct same-daemon membership after the durable journal has
    /// independently passed validation.
    ///
    /// # Errors
    ///
    /// Returns [`SessionStoreError`] when the overlay contains non-membership
    /// events, durable loaded-agent markers, invalid session targets, sequence
    /// gaps, or an unload without a preceding process-local load.
    pub fn apply_ephemeral_membership_overlay(
        &mut self,
        events: &[PersistedSessionEvent],
    ) -> Result<(), SessionStoreError> {
        validate_ephemeral_membership_overlay(self.session_id.as_str(), events)?;
        for record in events {
            self.validate_transition(&record.event)?;
            self.apply_event(&record.event);
        }
        Ok(())
    }

    fn next_event_seq(&self) -> PersistedSessionEventSeq {
        self.next_event_seq
    }

    fn advance_next_event_seq(&mut self) {
        self.next_event_seq = self.next_event_seq.next();
    }

    fn validate_transition(&self, event: &Event) -> Result<(), SessionStoreError> {
        if let Event::SessionPeerLaneChanged(change) = event {
            self.validate_peer_lane(change)?;
        }
        if let Event::SessionPeerConsentChanged(change) = event {
            use tau_proto::peer_consent::PeerDecision;
            let offer = &change.offer;
            let previous = self
                .peer_consents
                .iter()
                .find(|c| c.local.peer.session == offer.peer.session);
            let allowed = match change.decision {
                PeerDecision::Offer => previous.is_none() && self.peer_consents.len() < 256,
                PeerDecision::Accept(_) => previous.map_or(self.peer_consents.len() < 256, |c| {
                    c.local == *offer && c.accepted.is_none()
                }),
                PeerDecision::Revoke => previous.is_some_and(|c| c.local == *offer),
            };
            if !allowed || self.main_agent_id.as_ref() != Some(&offer.owner.main.agent) {
                return Err(SessionStoreError::InvalidEvent {
                    message: "invalid local peer consent transition".into(),
                });
            }
        }
        if let Event::SessionChannelRouteChanged(change) = event {
            if self.main_agent_id.is_none()
                || change.assignment.as_ref().is_some_and(|a| {
                    self.main_agent_id.as_ref() != Some(&a.issuer.agent)
                        || (a.target.agent == a.issuer.agent
                            && (!a.denies_inbound() || a.current.is_some() || a.request.is_some()))
                })
            {
                return Err(SessionStoreError::InvalidEvent {
                    message: "invalid canonical main, delegate or native filter".into(),
                });
            }
            if change.assignment.is_some()
                && 256 <= self.channel_routes.len()
                && !self
                    .channel_routes
                    .iter()
                    .any(|r| r.instance == change.instance && r.scope == change.scope)
            {
                return Err(SessionStoreError::InvalidEvent {
                    message: "session route limit reached".into(),
                });
            }
        }
        let invalid = match event {
            Event::SessionAgentLoaded(loaded) if loaded.main => self
                .main_agent_id
                .as_ref()
                .is_some_and(|main| main != &loaded.agent_id),
            Event::SessionAgentUnloaded(unloaded) => {
                self.main_agent_id.as_ref() == Some(&unloaded.agent_id)
            }
            _ => false,
        };
        if invalid {
            return Err(SessionStoreError::InvalidEvent {
                message: "the session main agent cannot be replaced or unloaded".to_owned(),
            });
        }
        Ok(())
    }

    fn apply_event(&mut self, event: &Event) {
        match event {
            Event::SessionPeerLaneChanged(change) => self.apply_peer_lane(change),
            Event::SessionPeerConsentChanged(change) => {
                use tau_proto::peer_consent::{PeerConsent, PeerDecision};
                match change.decision {
                    PeerDecision::Offer | PeerDecision::Accept(_) => {
                        let accepted = match change.decision {
                            PeerDecision::Accept(id) => Some(id),
                            _ => None,
                        };
                        if let Some(c) = self
                            .peer_consents
                            .iter_mut()
                            .find(|c| c.local == change.offer)
                        {
                            c.accepted = accepted;
                        } else {
                            self.peer_consents.push(PeerConsent {
                                local: change.offer.clone(),
                                accepted,
                            });
                        }
                    }
                    PeerDecision::Revoke => {
                        self.peer_consents.retain(|c| c.local != change.offer);
                        self.peer_lanes
                            .retain(|l| l.denied() || l.peer != change.offer.peer.session);
                    }
                }
            }
            Event::SessionChannelRouteChanged(change) => {
                self.channel_routes
                    .retain(|r| r.instance != change.instance || r.scope != change.scope);
                if change.assignment.is_some() {
                    self.channel_routes.push((**change).clone());
                }
            }
            Event::SessionAgentLoaded(loaded) if loaded.session_id == self.session_id => {
                if loaded.main {
                    self.main_agent_id = Some(loaded.agent_id.clone());
                }
                self.loaded_agents.insert(loaded.agent_id.clone());
            }
            Event::SessionAgentUnloaded(unloaded) if unloaded.session_id == self.session_id => {
                self.loaded_agents.remove(&unloaded.agent_id);
            }
            _ => {}
        }
    }
}

/// Session event store for loaded-agent and fallback message facts.
///
/// Durable stores append session facts to `<sessions_dir>/<session_id>` and
/// maintain the corresponding metadata/lock sidecars. A durable store also
/// keeps ephemeral-agent membership in a separately sequenced process-local
/// overlay: it composes that overlay only after durable validation for
/// same-daemon replay, and restart discards it. Wholly ephemeral stores keep
/// the folded membership view and session-scoped execution/restore facts in
/// memory only: they never create the sessions root, session directories, event
/// logs, metadata, or locks. Both ordinary session events and execution/restore
/// facts remain available for same-daemon replay.
///
/// Durable frame failures return their original I/O error after an exact-EOF
/// rollback. If truncation cannot restore that EOF, the store poisons only that
/// ordinary or restore journal and rejects later appends before reopening it.
/// Harness-managed stores advance exclusive incremental in-memory folds through
/// the lifecycle-owned persistence engine. Ordinary public constructors are
/// read-only inspection views.
///
/// Durable replay and memory-only parity follow
/// `ARCH-tau-core`.
#[derive(Debug)]
pub struct SessionStore {
    sessions_dir: PathBuf,
    /// Whether test fixture appends prepare missing managed streams on demand.
    #[cfg(any(test, feature = "test-persistence"))]
    fixture_auto_prepare: bool,
    sessions: HashMap<SessionId, SessionMembership>,
    /// Ordinary replay records retained by a wholly ephemeral session.
    ephemeral_events: HashMap<SessionId, Vec<PersistedSessionEvent>>,
    /// Memory-only membership overlay for ephemeral agents in durable sessions.
    ///
    /// These records use an independent process-local sequence so they cannot
    /// introduce gaps into the durable session journal.
    ephemeral_membership_overlay: HashMap<SessionId, MembershipOverlay>,
    restore_events: HashMap<SessionId, Vec<PersistedSessionEvent>>,
    mode: SessionPersistenceMode,
    /// Unique Harness-lifecycle persistence owner for managed durable streams.
    persistence_owner: Option<Arc<SemanticPersistenceOwner>>,
    /// Atomic accepted live projections for managed sessions.
    managed: HashMap<SessionId, ManagedSessionProjection>,
    /// Ordinary-session generation capabilities.
    session_leases: HashMap<SessionId, PersistenceLease>,
    /// Restore-stream generation capabilities.
    restore_leases: HashMap<SessionId, PersistenceLease>,
}

/// Process-local membership in a durable session.
#[derive(Debug, Default)]
struct MembershipOverlay {
    /// Independently sequenced loads and unloads.
    events: Vec<PersistedSessionEvent>,
    /// Even unloaded IDs must stay disjoint: replay applies this entire
    /// overlay after all durable records, not in original interleaving order.
    touched: HashSet<AgentId>,
}

/// Complete accepted ordinary/restore projection for one managed session.
#[derive(Clone, Debug)]
struct ManagedSessionProjection {
    /// Optional timer cut from preparation, never from activity timestamps.
    previous_timer_stop: Option<UnixMicros>,
    /// Visible ordinary membership including process-local agents.
    membership: SessionMembership,
    /// Full durable fold only when a fresh runtime hides a predecessor.
    cumulative_membership: Option<SessionMembership>,
    /// Same-daemon ordinary replay, including asynchronous suffix.
    events: EventHistory,
    /// Predecessor prefix hidden only from a fresh runtime's ordinary replay.
    hidden_predecessor_events: Vec<PersistedSessionEvent>,
    /// Same-daemon restore replay, including asynchronous suffix.
    restore_events: EventHistory,
    /// Durable restore sequence cursor, independent of fresh-runtime
    /// visibility.
    restore_next_seq: PersistedSessionEventSeq,
    /// Canonical prepared manifest authority.
    meta: SessionMeta,
}

impl SessionStore {
    #[cfg(any(test, feature = "test-persistence"))]
    fn wait_for_fixture_durability(&self) -> Result<(), SessionStoreError> {
        if !self.fixture_auto_prepare {
            return Ok(());
        }
        let owner = self
            .persistence_owner
            .as_ref()
            .expect("managed fixture retains its persistence owner");
        owner
            .wait_for_fixture_durability()
            .map_err(SessionStoreError::Persistence)
    }

    #[cfg(any(test, feature = "test-persistence"))]
    fn complete_fixture_session_streams(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionStoreError> {
        let directory = self.session_dir(session_id);
        if !directory.join("meta.json").exists() {
            return Ok(());
        }
        for path in [
            directory.join("events.cbor"),
            directory.join("restore-events.cbor"),
        ] {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|source| SessionStoreError::Open { path, source })?;
        }
        Ok(())
    }

    fn require_mutation_authority(&self) -> Result<(), SessionStoreError> {
        if self.mode.is_durable() && self.persistence_owner.is_none() {
            return Err(SessionStoreError::Persistence(
                PersistenceAdmissionError::Unavailable,
            ));
        }
        Ok(())
    }
    /// Opens the session store and eagerly loads existing session logs.
    pub fn open(sessions_dir: impl Into<PathBuf>) -> Result<Self, SessionStoreError> {
        let sessions_dir = sessions_dir.into();
        let mut store = Self::open_lazy(sessions_dir.clone())?;
        for entry in fs::read_dir(&sessions_dir).map_err(|source| SessionStoreError::Read {
            path: sessions_dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| SessionStoreError::Read {
                path: sessions_dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_dir() || !path.join("events.cbor").exists() {
                continue;
            }
            let session_id = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| SessionStoreError::InvalidSessionDir { path: path.clone() })?;
            store.load_session_if_needed(session_id)?;
        }
        Ok(store)
    }

    /// Opens the session store without loading existing session logs.
    pub fn open_lazy(sessions_dir: impl Into<PathBuf>) -> Result<Self, SessionStoreError> {
        Ok(Self::read_only(sessions_dir))
    }

    fn read_only(sessions_dir: impl Into<PathBuf>) -> Self {
        let sessions_dir = sessions_dir.into();
        Self {
            sessions_dir,
            #[cfg(any(test, feature = "test-persistence"))]
            fixture_auto_prepare: false,
            sessions: HashMap::new(),
            ephemeral_events: HashMap::new(),
            ephemeral_membership_overlay: HashMap::new(),
            restore_events: HashMap::new(),
            mode: SessionPersistenceMode::Durable,
            persistence_owner: None,
            managed: HashMap::new(),
            session_leases: HashMap::new(),
            restore_leases: HashMap::new(),
        }
    }

    /// Opens a managed fixture writer when test persistence support is active.
    #[cfg(any(test, feature = "test-persistence"))]
    #[doc(hidden)]
    pub fn open_fixture(sessions_dir: impl Into<PathBuf>) -> Result<Self, SessionStoreError> {
        let owner = Arc::new(
            SemanticPersistenceOwner::new(Default::default())
                .map_err(SessionStoreError::Persistence)?,
        );
        let sessions_dir = sessions_dir.into();
        let mut store = Self::open_managed(sessions_dir.clone(), owner)?;
        for entry in fs::read_dir(&sessions_dir).map_err(|source| SessionStoreError::Read {
            path: sessions_dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| SessionStoreError::Read {
                path: sessions_dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_dir() || !path.join("events.cbor").exists() {
                continue;
            }
            let session_id = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| SessionStoreError::InvalidSessionDir { path: path.clone() })?;
            store.load_session_if_needed(session_id)?;
        }
        store.fixture_auto_prepare = true;
        Ok(store)
    }

    /// Opens an in-memory session store that never reads or writes session
    /// event state, metadata, or locks below `sessions_dir`.
    ///
    /// The path is retained only so callers can keep using the same layout
    /// helpers for diagnostics; no directory is created by this constructor.
    pub fn open_ephemeral(sessions_dir: impl Into<PathBuf>) -> Result<Self, SessionStoreError> {
        Ok(Self {
            sessions_dir: sessions_dir.into(),
            #[cfg(any(test, feature = "test-persistence"))]
            fixture_auto_prepare: false,
            sessions: HashMap::new(),
            ephemeral_events: HashMap::new(),
            ephemeral_membership_overlay: HashMap::new(),
            restore_events: HashMap::new(),
            mode: SessionPersistenceMode::Ephemeral,
            persistence_owner: None,
            managed: HashMap::new(),
            session_leases: HashMap::new(),
            restore_leases: HashMap::new(),
        })
    }

    /// Opens a durable session store managed by the unique Harness owner.
    pub fn open_managed(
        sessions_dir: impl Into<PathBuf>,
        owner: Arc<SemanticPersistenceOwner>,
    ) -> Result<Self, SessionStoreError> {
        let sessions_dir = sessions_dir.into();
        owner
            .prepare_root(sessions_dir.clone())
            .map_err(SessionStoreError::Persistence)?;
        Ok(Self {
            sessions_dir,
            #[cfg(any(test, feature = "test-persistence"))]
            fixture_auto_prepare: false,
            sessions: HashMap::new(),
            ephemeral_events: HashMap::new(),
            ephemeral_membership_overlay: HashMap::new(),
            restore_events: HashMap::new(),
            mode: SessionPersistenceMode::Durable,
            persistence_owner: Some(owner),
            managed: HashMap::new(),
            session_leases: HashMap::new(),
            restore_leases: HashMap::new(),
        })
    }

    /// Explicitly prepares the canonical manifest plus ordinary and restore
    /// streams.
    pub fn prepare_session(
        &mut self,
        session_id: &str,
        mode: SessionPreparationMode,
    ) -> Result<crate::SessionPreparationStatus, SessionStoreError> {
        self.prepare_session_for_startup(session_id, mode, None)
    }

    /// Prepares the selected session and admits its shared agent provenance
    /// before the harness can begin partial rehydration.
    pub fn prepare_session_for_startup(
        &mut self,
        session_id: &str,
        mode: SessionPreparationMode,
        startup: Option<crate::SessionStartupAdmission>,
    ) -> Result<crate::SessionPreparationStatus, SessionStoreError> {
        let session_id = validate_session_id(session_id)?;
        let owner =
            self.persistence_owner.as_ref().cloned().ok_or({
                SessionStoreError::Persistence(PersistenceAdmissionError::Unavailable)
            })?;
        let directory = self.session_dir(&session_id);
        let overlay = self.ephemeral_membership_overlay.get(&session_id);
        let prepared = match owner.prepare_session_for_startup(
            session_id.clone(),
            directory.join("events.cbor"),
            directory.join("restore-events.cbor"),
            mode,
            startup,
            overlay
                .map(|o| o.touched.iter().cloned().collect())
                .unwrap_or_default(),
        ) {
            Ok(prepared) => prepared,
            Err(PersistenceAdmissionError::StreamNotFound)
                if matches!(mode, SessionPreparationMode::Resume) =>
            {
                return Err(SessionStoreError::SessionNotFound { session_id });
            }
            Err(error) => return Err(SessionStoreError::Persistence(error)),
        };
        let fresh_runtime =
            matches!(
                mode,
                SessionPreparationMode::New | SessionPreparationMode::Create
            ) || !matches!(prepared.status, crate::SessionPreparationStatus::Resumed);
        let status = prepared.status;
        let (mut membership, cumulative_membership, events, hidden_predecessor_events) =
            if fresh_runtime && !prepared.events.is_empty() {
                let mut visible = SessionMembership::from_events(session_id.clone(), &[]);
                visible.next_event_seq = prepared.membership.next_event_seq();
                (
                    visible,
                    Some(prepared.membership),
                    Vec::new(),
                    prepared.events,
                )
            } else {
                (prepared.membership, None, prepared.events, Vec::new())
            };
        // Overlay events were validated on admission and the worker checked
        // disjointness under the session lock before publishing either lease.
        if let Some(overlay) = overlay {
            for record in &overlay.events {
                membership.apply_event(&record.event);
            }
        }
        let restore_next_seq = PersistedSessionEventSeq::new(prepared.restore_events.len() as u64);
        self.sessions.remove(&session_id);
        self.session_leases
            .insert(session_id.clone(), prepared.session_lease);
        self.restore_leases
            .insert(session_id.clone(), prepared.restore_lease);
        self.managed.insert(
            session_id,
            ManagedSessionProjection {
                previous_timer_stop: prepared.previous_timer_stop,
                membership,
                cumulative_membership,
                events: events.into(),
                hidden_predecessor_events,
                restore_events: if fresh_runtime {
                    EventHistory::default()
                } else {
                    prepared.restore_events.into()
                },
                restore_next_seq,
                meta: prepared.meta,
            },
        );
        Ok(status)
    }

    /// Return the prior timer cut recovered for this session binding.
    pub fn previous_timer_stop(&self, session_id: &SessionId) -> Option<UnixMicros> {
        self.managed.get(session_id)?.previous_timer_stop
    }

    /// Releases both managed streams before shutdown or maintenance.
    pub fn release_session(
        &mut self,
        session_id: &str,
        timeout: std::time::Duration,
    ) -> Result<(), SessionStoreError> {
        let session_id = validate_session_id(session_id)?;
        let Some(owner) = self.persistence_owner.as_ref() else {
            return Ok(());
        };
        let leases =
            [
                self.session_leases.get(&session_id).cloned().ok_or({
                    SessionStoreError::Persistence(PersistenceAdmissionError::StaleLease)
                })?,
                self.restore_leases.get(&session_id).cloned().ok_or({
                    SessionStoreError::Persistence(PersistenceAdmissionError::StaleLease)
                })?,
            ];
        owner
            .release(&leases, timeout)
            .map_err(SessionStoreError::Persistence)?;
        self.finish_managed_release(session_id.as_str());
        Ok(())
    }

    /// Clones the exact active leases for one Harness-owned group release.
    #[must_use]
    pub fn managed_persistence_leases(&self, session_id: &str) -> Vec<PersistenceLease> {
        let Ok(session_id) = validate_session_id(session_id) else {
            return Vec::new();
        };
        self.session_leases
            .get(&session_id)
            .into_iter()
            .chain(self.restore_leases.get(&session_id))
            .cloned()
            .collect()
    }

    /// Drops one live session projection only after group release completed.
    pub fn finish_managed_release(&mut self, session_id: &str) {
        let Ok(session_id) = validate_session_id(session_id) else {
            return;
        };
        if self.managed.remove(&session_id).is_none() {
            return;
        }
        self.session_leases.remove(&session_id);
        self.restore_leases.remove(&session_id);
        self.sessions.remove(&session_id);
        self.restore_events.remove(&session_id);
        self.ephemeral_membership_overlay.remove(&session_id);
    }

    fn session_dir(&self, session_id: &SessionId) -> PathBuf {
        self.sessions_dir.join(session_id.as_str())
    }

    fn load_session_if_needed(&mut self, session_id: &str) -> Result<(), SessionStoreError> {
        if self.mode.is_ephemeral() {
            return Ok(());
        }
        let sid = validate_session_id(session_id)?;
        if self.sessions.contains_key(&sid) {
            return Ok(());
        }
        let dir = self.session_dir(&sid);
        let Some(events) = load_optional_session_events(&dir.join("events.cbor"))? else {
            return Ok(());
        };
        // Diagnose incompatible journals even when creation stopped before
        // manifest publication, but never cache an uncommitted session.
        let membership = SessionMembership::try_from_events(sid.clone(), &events)?;
        let path = dir.join("meta.json");
        match read_meta(&path) {
            Ok(_) => {}
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(SessionStoreError::Read { path, source }),
        }
        self.sessions.insert(sid, membership);
        Ok(())
    }

    /// Appends one session membership or fallback event.
    ///
    /// # Errors
    ///
    /// Returns [`SessionStoreError`] for invalid events or ids, lock and
    /// durable I/O failures, or an ordinary journal poisoned by uncertain
    /// rollback.
    pub fn append_session_event(
        &mut self,
        session_id: &str,
        source: Option<PersistedEventSource>,
        event: Event,
    ) -> Result<AppendOutcome, SessionStoreError> {
        self.append_session_event_at(session_id, source, event, UnixMicros::now())
    }

    /// Like [`Self::append_session_event`] with an explicit timestamp.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::append_session_event`]. A durable
    /// frame failure returns its original error after successful rollback.
    pub fn append_session_event_at(
        &mut self,
        session_id: &str,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<AppendOutcome, SessionStoreError> {
        self.append_session_event_at_with_persistence(
            session_id,
            source,
            event,
            recorded_at,
            SessionPersistenceMode::Durable,
        )
    }

    /// Like [`Self::append_session_event_at`] with an explicit event policy.
    ///
    /// In a wholly ephemeral store, all accepted session facts remain in
    /// memory. In a durable store, an ephemeral event is restricted to
    /// `SessionAgentLoaded { ephemeral: true, .. }` and a matched unload
    /// lifecycle.
    /// Such records enter a separately sequenced process-local overlay and
    /// never consume a durable journal sequence. Before preparation, loading
    /// an existing session for its first overlay can read the journal; live
    /// publication uses the prepared projection.
    ///
    /// # Errors
    ///
    /// Returns [`SessionStoreError`] for invalid session facts or identifiers,
    /// non-membership/durable-agent facts requested as ephemeral in a durable
    /// store, unmatched overlay unloads, lock failures, or durable I/O
    /// failures. A durable append commits or validates the canonical session
    /// manifest before creating its journal. Rollback uncertainty poisons only
    /// the selected durable journal. Complete frames advance sequences,
    /// membership, and the derived activity hint before background writeback.
    pub fn append_session_event_at_with_persistence(
        &mut self,
        session_id: &str,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
        event_persistence: SessionPersistenceMode,
    ) -> Result<AppendOutcome, SessionStoreError> {
        self.require_mutation_authority()?;
        let sid = validate_session_id(session_id)?;
        validate_session_event(session_id, &event)?;
        let write_to_disk = self.mode.is_durable() && event_persistence.is_durable();
        if self.mode.is_durable() && event_persistence.is_ephemeral() {
            return self.append_membership_overlay(sid, source, event, recorded_at);
        }
        #[cfg(any(test, feature = "test-persistence"))]
        if write_to_disk && self.fixture_auto_prepare && !self.session_leases.contains_key(&sid) {
            self.complete_fixture_session_streams(&sid)?;
            self.prepare_session(session_id, SessionPreparationMode::CreateOrResume)?;
        }
        if write_to_disk {
            let outcome = self.append_managed_session_event(sid, source, event, recorded_at)?;
            #[cfg(any(test, feature = "test-persistence"))]
            self.wait_for_fixture_durability()?;
            return Ok(outcome);
        }
        let tree = self
            .sessions
            .entry(sid.clone())
            .or_insert_with(|| SessionMembership::from_events(sid.clone(), &[]));
        tree.validate_transition(&event)?;
        let seq = tree.next_event_seq();
        tree.apply_event(&event);
        tree.advance_next_event_seq();
        self.ephemeral_events
            .entry(sid)
            .or_default()
            .push(PersistedSessionEvent {
                seq,
                source,
                event,
                recorded_at,
            });
        Ok(AppendOutcome {
            seq,
            folded_node_id: None,
        })
    }

    /// Update the visible fold only. A load cannot bind main and unload
    /// requires a still-loaded overlay ID, so neither can change durable state.
    fn append_membership_overlay(
        &mut self,
        sid: SessionId,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<AppendOutcome, SessionStoreError> {
        validate_ephemeral_membership_overlay_event(sid.as_str(), &event)?;
        if !self.managed.contains_key(&sid) {
            self.load_session_if_needed(sid.as_str())?;
        }
        let id = membership_agent(&event).expect("validated membership overlay");
        let touched = self
            .ephemeral_membership_overlay
            .get(&sid)
            .is_some_and(|o| o.touched.contains(id));
        let loaded = self
            .session(sid.as_str())
            .is_some_and(|tree| tree.contains_agent(id));
        if matches!(event, Event::SessionAgentUnloaded(_)) && !(touched && loaded) {
            return Err(unmatched_overlay_unload());
        }
        if !touched
            && (loaded
                || self
                    .managed
                    .get(&sid)
                    .and_then(|p| p.cumulative_membership.as_ref())
                    .is_some_and(|full| full.contains_agent(id)))
        {
            return Err(membership_conflict());
        }
        let tree = if let Some(projection) = self.managed.get_mut(&sid) {
            &mut projection.membership
        } else {
            self.sessions
                .entry(sid.clone())
                .or_insert_with(|| SessionMembership::from_events(sid.clone(), &[]))
        };
        let overlay = self.ephemeral_membership_overlay.entry(sid).or_default();
        let seq = PersistedSessionEventSeq::new(overlay.events.len() as u64);
        overlay.touched.insert(id.clone());
        tree.apply_event(&event);
        overlay.events.push(PersistedSessionEvent {
            seq,
            source,
            event,
            recorded_at,
        });
        Ok(AppendOutcome {
            seq,
            folded_node_id: None,
        })
    }

    fn append_managed_session_event(
        &mut self,
        session_id: SessionId,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<AppendOutcome, SessionStoreError> {
        let lease =
            self.session_leases.get(&session_id).cloned().ok_or({
                SessionStoreError::Persistence(PersistenceAdmissionError::NotPrepared)
            })?;
        let count = lease
            .try_reserve_frame()
            .map_err(SessionStoreError::Persistence)?;
        let projection = self
            .managed
            .get(&session_id)
            .ok_or(SessionStoreError::Persistence(
                PersistenceAdmissionError::NotPrepared,
            ))?;
        let seq = projection.membership.next_event_seq();
        if let Some(id) = membership_agent(&event)
            && self
                .ephemeral_membership_overlay
                .get(&session_id)
                .is_some_and(|o| o.touched.contains(id))
        {
            return Err(membership_conflict());
        }
        projection.membership.validate_transition(&event)?;
        if let Some(full) = &projection.cumulative_membership {
            full.validate_transition(&event)?;
        }
        let record = PersistedSessionEvent {
            seq,
            source,
            event,
            recorded_at,
        };
        let validation_charge = fold_memory::serialization_scratch(&record.event);
        let reservation = count
            .reserve_bytes(RetentionCharge {
                replacement: validation_charge,
                ..Default::default()
            })
            .map_err(SessionStoreError::Persistence)?;
        let measured = encoded_size_with_limit(&record, MAX_RECORD_BYTES).ok_or_else(|| {
            SessionStoreError::RecordTooLarge {
                path: self.session_dir(&session_id).join("events.cbor"),
                record_length: MAX_RECORD_BYTES + 1,
                maximum: MAX_RECORD_BYTES,
            }
        })? as usize;
        let reservation = reservation
            .extend_to(RetentionCharge {
                frame: measured.saturating_add(8),
                replacement: validation_charge
                    .saturating_add(managed_session_append_charge(projection, &record, false)),
                checkpoint: 0,
                projections: 0,
            })
            .map_err(SessionStoreError::Persistence)?;
        let mut payload = Vec::with_capacity(measured);
        ciborium::into_writer(&record, &mut payload).map_err(|source| {
            SessionStoreError::Encode {
                path: self.session_dir(&session_id).join("events.cbor"),
                source,
            }
        })?;
        let target = self
            .managed
            .get_mut(&session_id)
            .expect("managed session remains installed");
        reservation
            .commit_fold(StagedFrame::ordinary(payload, None), || {
                target.membership.apply_event(&record.event);
                target.membership.advance_next_event_seq();
                if let Some(full) = &mut target.cumulative_membership {
                    full.apply_event(&record.event);
                    full.advance_next_event_seq();
                }
                target.events.push(record);
            })
            .map_err(SessionStoreError::Persistence)?;
        Ok(AppendOutcome {
            seq,
            folded_node_id: None,
        })
    }

    /// Loads durable or same-daemon ephemeral session events.
    pub fn session_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<PersistedSessionEvent>, SessionStoreError> {
        if self.mode.is_ephemeral() {
            let session_id = validate_session_id(session_id)?;
            let events = self
                .ephemeral_events
                .get(&session_id)
                .cloned()
                .unwrap_or_default();
            SessionMembership::try_from_events(session_id, &events)?;
            return Ok(events);
        }
        let session_id = validate_session_id(session_id)?;
        if let Some(projection) = self.managed.get(&session_id) {
            return Ok(projection.events.snapshot());
        }
        let events = load_session_events(&self.session_dir(&session_id).join("events.cbor"))?;
        SessionMembership::try_from_events(session_id, &events)?;
        Ok(events)
    }

    /// Returns complete validated durable history even when a New binding hides
    /// its predecessor prefix from runtime replay.
    pub fn durable_session_history(
        &self,
        session_id: &str,
    ) -> Result<Vec<PersistedSessionEvent>, SessionStoreError> {
        if self.mode.is_ephemeral() {
            return self.session_events(session_id);
        }
        let session_id = validate_session_id(session_id)?;
        if let Some(projection) = self.managed.get(&session_id) {
            let mut events = projection.hidden_predecessor_events.clone();
            events.extend(projection.events.iter().cloned());
            return Ok(events);
        }
        let events = load_session_events(&self.session_dir(&session_id).join("events.cbor"))?;
        SessionMembership::try_from_events(session_id, &events)?;
        Ok(events)
    }

    /// Returns the validated process-local ephemeral-agent membership overlay.
    ///
    /// Durable session replay validates its on-disk snapshot independently,
    /// then applies this strictly membership-only overlay so late
    /// subscribers in the same daemon still see ephemeral agents without
    /// allowing cached durable members to bypass journal validation.
    ///
    /// # Errors
    ///
    /// Returns [`SessionStoreError`] for an invalid session id or an internally
    /// inconsistent overlay sequence, event category, session target, or
    /// load/unload lifecycle.
    pub fn ephemeral_membership_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<PersistedSessionEvent>, SessionStoreError> {
        let session_id = validate_session_id(session_id)?;
        if self.mode.is_ephemeral() {
            return Ok(Vec::new());
        }
        let events = self
            .ephemeral_membership_overlay
            .get(&session_id)
            .map(|o| o.events.clone())
            .unwrap_or_default();
        validate_ephemeral_membership_overlay(session_id.as_str(), &events)?;
        Ok(events)
    }

    /// Appends one session-scoped execution/restore fact.
    ///
    /// # Errors
    ///
    /// Returns [`SessionStoreError`] for invalid restore facts or session ids,
    /// lock and foreground I/O failures, or a restore journal poisoned by an
    /// unrestored partial write. Locked replay truncates only an incomplete EOF
    /// crash tail before choosing the next sequence; complete invalid frames
    /// fail closed unchanged.
    pub fn append_session_restore_event_at(
        &mut self,
        session_id: &str,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<(), SessionStoreError> {
        self.require_mutation_authority()?;
        validate_restore_event(&event)?;
        let sid = validate_session_id(session_id)?;
        if self.mode.is_ephemeral() {
            let events = self.restore_events.entry(sid).or_default();
            let seq = PersistedSessionEventSeq::new(events.len() as u64);
            events.push(PersistedSessionEvent {
                seq,
                source,
                event,
                recorded_at,
            });
            return Ok(());
        }
        #[cfg(any(test, feature = "test-persistence"))]
        if self.fixture_auto_prepare && !self.restore_leases.contains_key(&sid) {
            self.complete_fixture_session_streams(&sid)?;
            self.prepare_session(session_id, SessionPreparationMode::CreateOrResume)?;
        }
        self.append_managed_restore_event(sid, source, event, recorded_at)?;
        #[cfg(any(test, feature = "test-persistence"))]
        self.wait_for_fixture_durability()?;
        Ok(())
    }

    fn append_managed_restore_event(
        &mut self,
        session_id: SessionId,
        source: Option<PersistedEventSource>,
        event: Event,
        recorded_at: UnixMicros,
    ) -> Result<(), SessionStoreError> {
        let lease =
            self.restore_leases.get(&session_id).cloned().ok_or({
                SessionStoreError::Persistence(PersistenceAdmissionError::NotPrepared)
            })?;
        let count = lease
            .try_reserve_frame()
            .map_err(SessionStoreError::Persistence)?;
        let projection = self
            .managed
            .get(&session_id)
            .ok_or(SessionStoreError::Persistence(
                PersistenceAdmissionError::NotPrepared,
            ))?;
        let seq = projection.restore_next_seq;
        let record = PersistedSessionEvent {
            seq,
            source,
            event,
            recorded_at,
        };
        let validation_charge = fold_memory::serialization_scratch(&record.event);
        let reservation = count
            .reserve_bytes(RetentionCharge {
                replacement: validation_charge,
                ..Default::default()
            })
            .map_err(SessionStoreError::Persistence)?;
        let measured = encoded_size_with_limit(&record, MAX_RECORD_BYTES).ok_or_else(|| {
            SessionStoreError::RecordTooLarge {
                path: self.session_dir(&session_id).join("restore-events.cbor"),
                record_length: MAX_RECORD_BYTES + 1,
                maximum: MAX_RECORD_BYTES,
            }
        })? as usize;
        let reservation = reservation
            .extend_to(RetentionCharge {
                frame: measured.saturating_add(8),
                replacement: validation_charge
                    .saturating_add(managed_session_append_charge(projection, &record, true)),
                checkpoint: 0,
                projections: 0,
            })
            .map_err(SessionStoreError::Persistence)?;
        let mut payload = Vec::with_capacity(measured);
        ciborium::into_writer(&record, &mut payload).map_err(|source| {
            SessionStoreError::Encode {
                path: self.session_dir(&session_id).join("restore-events.cbor"),
                source,
            }
        })?;
        let target = self
            .managed
            .get_mut(&session_id)
            .expect("managed session remains installed");
        reservation
            .commit_fold(StagedFrame::ordinary(payload, None), || {
                target.restore_events.push(record);
                target.restore_next_seq = seq.next();
            })
            .map_err(SessionStoreError::Persistence)
    }

    /// Loads session-scoped execution/restore facts.
    ///
    /// Durable stores read `<session>/restore-events.cbor`; ephemeral stores
    /// return same-daemon in-memory restore facts.
    pub fn session_restore_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<PersistedSessionEvent>, SessionStoreError> {
        if self.mode.is_ephemeral() {
            let session_id = validate_session_id(session_id)?;
            return Ok(self
                .restore_events
                .get(&session_id)
                .cloned()
                .unwrap_or_default());
        }
        let session_id = validate_session_id(session_id)?;
        if let Some(projection) = self.managed.get(&session_id) {
            return Ok(projection.restore_events.snapshot());
        }
        let path = self.session_dir(&session_id).join("restore-events.cbor");
        let events = load_session_events(&path)?;
        for record in &events {
            validate_restore_event(&record.event)?;
        }
        Ok(events)
    }

    /// Acquires the session writer lock and repairs an incomplete
    /// restore-journal EOF crash tail when present.
    ///
    /// # Errors
    ///
    /// Returns [`SessionStoreError`] for invalid ids, lock or journal I/O
    /// failure, a complete invalid frame, or inability to truncate an
    /// incomplete EOF crash tail.
    pub fn lock_and_recover_session_restore_events(
        &mut self,
        session_id: &str,
    ) -> Result<(), SessionStoreError> {
        self.require_mutation_authority()?;
        let sid = validate_session_id(session_id)?;
        if self.persistence_owner.is_some() && !self.managed.contains_key(&sid) {
            self.prepare_session(session_id, SessionPreparationMode::Resume)?;
        }
        Ok(())
    }

    /// Returns the storage root for session event containers.
    #[must_use]
    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Returns one session membership view, loading it on demand.
    pub fn load_session(
        &mut self,
        session_id: &str,
    ) -> Result<Option<&SessionMembership>, SessionStoreError> {
        let session_id = validate_session_id(session_id)?;
        if self.managed.contains_key(&session_id) {
            return Ok(self
                .managed
                .get(&session_id)
                .map(|projection| &projection.membership));
        }
        self.load_session_if_needed(session_id.as_str())?;
        Ok(self.sessions.get(&session_id))
    }

    /// Acquires the durable session lock before loading its membership view.
    ///
    /// Writers use this ordering when they need the folded view before their
    /// first append. It prevents retention cleanup from deleting the journal
    /// between loading its sequence cursor and acquiring write ownership.
    pub fn lock_and_load_session(
        &mut self,
        session_id: &str,
    ) -> Result<Option<&SessionMembership>, SessionStoreError> {
        self.require_mutation_authority()?;
        let sid = validate_session_id(session_id)?;
        if self.persistence_owner.is_some() {
            if !self.managed.contains_key(&sid) {
                let status =
                    self.prepare_session(session_id, SessionPreparationMode::CreateOrResume)?;
                if status == crate::SessionPreparationStatus::Created {
                    return Ok(None);
                }
            }
            return Ok(self
                .managed
                .get(&sid)
                .map(|projection| &projection.membership));
        }
        Ok(self.sessions.get(&sid))
    }

    /// Locks and loads an already-persisted session without creating a missing
    /// session directory, lock, journal, or metadata sidecar.
    ///
    /// The existence check occurs after the exclusive lock is held, so
    /// cooperative cleanup cannot delete the selected session between
    /// revalidation and later startup writes.
    pub fn lock_and_load_existing_session(
        &mut self,
        session_id: &str,
    ) -> Result<Option<&SessionMembership>, SessionStoreError> {
        self.require_mutation_authority()?;
        let sid = validate_session_id(session_id)?;
        if self.persistence_owner.is_some() {
            if !self.managed.contains_key(&sid) {
                self.prepare_session(session_id, SessionPreparationMode::Resume)?;
            }
            return Ok(self
                .managed
                .get(&sid)
                .map(|projection| &projection.membership));
        }
        Ok(self.sessions.get(&sid))
    }

    /// Borrow the process-local session journal, excluding durable sessions
    /// and their ephemeral-agent membership overlays.
    #[must_use]
    pub fn ephemeral_session_events(&self, id: &SessionId) -> Option<&[PersistedSessionEvent]> {
        self.mode
            .is_ephemeral()
            .then(|| self.ephemeral_events.get(id).map_or(&[][..], Vec::as_slice))
    }

    /// Borrow the current runtime's ordinary replay window without disk I/O or
    /// copying the journal. Excludes any predecessor hidden by a fresh binding.
    pub fn loaded_session_events(
        &self,
        id: &SessionId,
    ) -> impl DoubleEndedIterator<Item = &PersistedSessionEvent> + Clone {
        self.managed
            .get(id)
            .into_iter()
            .flat_map(|p| p.events.iter())
            .chain(self.ephemeral_session_events(id).unwrap_or_default())
    }

    /// Returns the canonical binding even when same-ID New hides prior
    /// membership. Identity alone does not imply a loaded or authorized agent.
    #[must_use]
    pub fn retained_main_agent_id(&self, session_id: &SessionId) -> Option<&AgentId> {
        self.managed
            .get(session_id)
            .map(|p| p.cumulative_membership.as_ref().unwrap_or(&p.membership))
            .or_else(|| self.sessions.get(session_id))
            .and_then(SessionMembership::main_agent_id)
    }

    /// Returns one already-loaded session membership view.
    #[must_use]
    pub fn session(&self, session_id: &str) -> Option<&SessionMembership> {
        let Ok(session_id) = validate_session_id(session_id) else {
            return None;
        };
        self.managed
            .get(&session_id)
            .map(|projection| &projection.membership)
            .or_else(|| self.sessions.get(&session_id))
    }

    /// Returns all loaded session membership views.
    #[must_use]
    pub fn sessions(&self) -> Vec<&SessionMembership> {
        self.managed
            .values()
            .map(|p| &p.membership)
            .chain(self.sessions.values())
            .collect()
    }

    /// Creates or refreshes the canonical durable-session manifest.
    pub fn record_session_meta(&mut self, session_id: &str) -> Result<(), SessionStoreError> {
        self.require_mutation_authority()?;
        if self.mode.is_ephemeral() {
            return Ok(());
        }
        let session_id = validate_session_id(session_id)?;
        if self.persistence_owner.is_some() {
            #[cfg(any(test, feature = "test-persistence"))]
            if self.fixture_auto_prepare && !self.session_leases.contains_key(&session_id) {
                self.complete_fixture_session_streams(&session_id)?;
                self.prepare_session(session_id.as_str(), SessionPreparationMode::CreateOrResume)?;
            }
            return self.record_managed_activity(&session_id);
        }
        let _ = self.lock_and_load_session(session_id.as_str())?;
        let path = self.session_dir(&session_id).join("meta.json");
        let now = unix_now();
        let mut meta = match read_meta(&path) {
            Ok(meta) => meta,
            Err(source) if source.kind() == io::ErrorKind::NotFound => SessionMeta {
                created_at: now,
                last_touched: now,
            },
            Err(source) => {
                return Err(SessionStoreError::Read {
                    path: path.clone(),
                    source,
                });
            }
        };
        meta.last_touched = now;
        write_meta(&path, &meta)
    }

    /// Refreshes the retention hint after operational use of a loaded durable
    /// agent.
    pub fn record_session_activity(&mut self, session_id: &str) -> Result<(), SessionStoreError> {
        self.require_mutation_authority()?;
        if self.mode.is_ephemeral() {
            return Ok(());
        }
        let session_id = validate_session_id(session_id)?;
        if self.persistence_owner.is_some() {
            return self.record_managed_activity(&session_id);
        }
        touch_meta(&self.session_dir(&session_id).join("meta.json"))
    }

    fn record_managed_activity(&mut self, session_id: &SessionId) -> Result<(), SessionStoreError> {
        let now = unix_now();
        let lease = self
            .session_leases
            .get(session_id)
            .ok_or(SessionStoreError::Persistence(
                PersistenceAdmissionError::NotPrepared,
            ))?;
        lease
            .try_touch_session(now)
            .map_err(SessionStoreError::Persistence)?;
        if let Some(projection) = self.managed.get_mut(session_id) {
            projection.meta.last_touched = projection.meta.last_touched.max(now);
        }
        Ok(())
    }
}

fn validate_session_id(session_id: &str) -> Result<SessionId, SessionStoreError> {
    SessionId::parse(session_id).map_err(|error| invalid_session_id(session_id, error.to_string()))
}

fn invalid_session_id(session_id: &str, message: impl Into<String>) -> SessionStoreError {
    SessionStoreError::InvalidSessionId {
        session_id: session_id.to_owned(),
        message: message.into(),
    }
}

fn validate_session_event(session_id: &str, event: &Event) -> Result<(), SessionStoreError> {
    match event {
        Event::SessionPeerLaneChanged(c) if c.lane().session == session_id => Ok(()),
        Event::SessionPeerConsentChanged(c)
            if c.offer.owner.session == session_id
                && c.offer.peer.session != c.offer.owner.session =>
        {
            Ok(())
        }
        Event::SessionChannelRouteChanged(c)
            if c.session_id == session_id
                && c.locator.instance() == c.instance.as_str()
                && matches!(
                    c.scope.lifetime(),
                    tau_proto::channel_route::RouteLifetime::Stable
                ) =>
        {
            Ok(())
        }
        Event::SessionAgentLoaded(loaded) if loaded.session_id == session_id => Ok(()),
        Event::SessionAgentUnloaded(unloaded) if unloaded.session_id == session_id => Ok(()),
        Event::SessionAgentLoaded(_) | Event::SessionAgentUnloaded(_) => {
            Err(SessionStoreError::InvalidEvent {
                message: "membership event session_id did not match target session".to_owned(),
            })
        }
        Event::AgentMessageSent(_) => Ok(()),
        _ if event.name().category() == &tau_proto::EventCategory::Message => Ok(()),
        _ => Err(SessionStoreError::InvalidEvent {
            message: "session store only persists membership or fallback message facts".to_owned(),
        }),
    }
}

fn membership_agent(event: &Event) -> Option<&AgentId> {
    match event {
        Event::SessionAgentLoaded(e) => Some(&e.agent_id),
        Event::SessionAgentUnloaded(e) => Some(&e.agent_id),
        _ => None,
    }
}

fn membership_conflict() -> SessionStoreError {
    SessionStoreError::InvalidEvent {
        message: "ephemeral and durable membership must use distinct agent IDs".into(),
    }
}

fn unmatched_overlay_unload() -> SessionStoreError {
    SessionStoreError::InvalidEvent {
        message: "ephemeral membership overlay unload has no process-local loaded agent".into(),
    }
}

/// Restrict a durable session's process-local overlay to ephemeral membership.
fn validate_ephemeral_membership_overlay_event(
    session_id: &str,
    event: &Event,
) -> Result<(), SessionStoreError> {
    validate_session_event(session_id, event)?;
    match event {
        Event::SessionAgentLoaded(loaded) if loaded.ephemeral && !loaded.main => Ok(()),
        Event::SessionAgentLoaded(_) => Err(SessionStoreError::InvalidEvent {
            message: "process-local membership overlay requires ephemeral loaded agents".to_owned(),
        }),
        Event::SessionAgentUnloaded(_) => Ok(()),
        _ => Err(SessionStoreError::InvalidEvent {
            message: "process-local membership overlay accepts only membership events".to_owned(),
        }),
    }
}

/// Validate one complete process-local overlay, including its local lifecycle.
fn validate_ephemeral_membership_overlay(
    session_id: &str,
    events: &[PersistedSessionEvent],
) -> Result<(), SessionStoreError> {
    let mut loaded = path_std_collections::HashSet::new();
    for (index, record) in events.iter().enumerate() {
        if record.seq.get() != index as u64 {
            return Err(SessionStoreError::InvalidEvent {
                message: "ephemeral membership overlay has non-sequential records".to_owned(),
            });
        }
        validate_ephemeral_membership_overlay_event(session_id, &record.event)?;
        match &record.event {
            Event::SessionAgentLoaded(event) => {
                loaded.insert(event.agent_id.clone());
            }
            Event::SessionAgentUnloaded(event) if loaded.remove(&event.agent_id) => {}
            Event::SessionAgentUnloaded(_) => return Err(unmatched_overlay_unload()),
            _ => unreachable!("overlay validation accepts only membership events"),
        }
    }
    Ok(())
}

pub(crate) fn validate_restore_event(event: &Event) -> Result<(), SessionStoreError> {
    match event {
        Event::ToolRequest(_) | Event::ToolStarted(_) => Ok(()),
        _ => Err(SessionStoreError::InvalidEvent {
            message: "session restore log only persists tool.request/tool.started".to_owned(),
        }),
    }
}

/// Lists session metadata across `sessions_dir` without taking flocks.
pub fn list_session_metas(sessions_dir: &Path) -> io::Result<Vec<(SessionId, SessionMeta)>> {
    let mut out = Vec::new();
    if !sessions_dir.exists() {
        return Ok(out);
    }
    for entry in fs::read_dir(sessions_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let meta_path = path.join("meta.json");
        let meta = match read_meta(&meta_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!(
                    "tau: skipping session {name}: failed to read {}: {error}",
                    meta_path.display()
                );
                continue;
            }
        };
        let session_id = match validate_session_id(name) {
            Ok(session_id) => session_id,
            Err(error) => {
                eprintln!("tau: skipping session {name}: {error}");
                continue;
            }
        };
        out.push((session_id, meta));
    }
    Ok(out)
}

/// Strictly reads every durable agent ever loaded by one canonical session.
pub fn read_session_ever_loaded_agents(
    session_dir: &Path,
    session_id: &SessionId,
) -> Result<std::collections::HashSet<tau_proto::AgentId>, SessionStoreError> {
    let (path, mut file, metadata) = open_session_journal(session_dir)?;
    let mut loaded = HashSet::new();
    let mut expected_seq = PersistedSessionEventSeq::new(0);
    read_cbor_records_from_file(&mut file, &path, |record: PersistedSessionEvent| {
        if record.seq != expected_seq {
            return Err(SessionStoreError::InvalidSequence {
                path: path.clone(),
                expected: expected_seq,
                actual: record.seq,
            });
        }
        expected_seq = expected_seq.next();
        validate_session_event(session_id.as_str(), &record.event)?;
        if let Event::SessionAgentLoaded(event) = record.event
            && !event.ephemeral
        {
            loaded.insert(event.agent_id);
        }
        Ok(())
    })?;
    if !path_still_names_file(&path, &metadata).map_err(|source| SessionStoreError::Read {
        path: path.clone(),
        source,
    })? {
        return Err(SessionStoreError::Read {
            path,
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "session journal was replaced during retention inspection",
            ),
        });
    }
    Ok(loaded)
}

fn open_session_journal(
    session_dir: &Path,
) -> Result<(PathBuf, File, fs::Metadata), SessionStoreError> {
    let path = session_dir.join("events.cbor");
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(&path)
        .map_err(|source| SessionStoreError::Open {
            path: path.clone(),
            source,
        })?;
    let metadata = file.metadata().map_err(|source| SessionStoreError::Read {
        path: path.clone(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(SessionStoreError::Open {
            path: path.clone(),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "session journal is not a real regular file",
            ),
        });
    }
    Ok((path, file, metadata))
}

/// Visit a finite ordinary session journal off-loop. The caller must verify
/// that its accepted cut is represented; filesystem EOF alone cannot prove it.
pub fn visit_bounded_session_history(
    session_dir: &Path,
    session: &SessionId,
    max_bytes: u64,
    mut visit: impl FnMut(PersistedSessionEvent),
) -> Result<u64, SessionStoreError> {
    let (path, file, metadata) = open_session_journal(session_dir)?;
    let len = metadata.len();
    if max_bytes < len {
        return Err(SessionStoreError::Read {
            path,
            source: io::Error::other("session history exceeds read budget"),
        });
    }
    let mut expected = PersistedSessionEventSeq::new(0);
    let mut reader = file.take(len);
    read_cbor_records_from_file(&mut reader, &path, |r: PersistedSessionEvent| {
        if r.seq != expected {
            return Err(SessionStoreError::InvalidSequence {
                path: path.clone(),
                expected,
                actual: r.seq,
            });
        }
        expected = expected.next();
        validate_session_event(session.as_str(), &r.event)?;
        visit(r);
        Ok(())
    })?;
    if reader.limit() != 0 {
        return Err(SessionStoreError::Read {
            path,
            source: io::Error::other("short session history"),
        });
    }
    Ok(len)
}

/// Best-effort check whether a session lock is currently held.
pub fn session_is_locked(sessions_dir: &Path, session_id: &str) -> io::Result<bool> {
    let session_id = validate_session_id(session_id)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let lock_path = sessions_dir.join(session_id.as_str()).join("lock");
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

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_meta(path: &Path) -> io::Result<SessionMeta> {
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_meta(path: &Path, meta: &SessionMeta) -> Result<(), SessionStoreError> {
    write_meta_with(path, meta, |_| Ok(()))
}

fn write_meta_with(
    path: &Path,
    meta: &SessionMeta,
    before_replace: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), SessionStoreError> {
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| SessionStoreError::Write {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, e),
    })?;
    let parent = path.parent().ok_or_else(|| SessionStoreError::Write {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, "manifest has no parent"),
    })?;
    let suffix = META_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".meta.json.{}.{}.tmp", std::process::id(), suffix));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut temp = options.open(&temp_path)?;
        temp.write_all(&bytes)?;
        drop(temp);
        before_replace(&temp_path)?;
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result.map_err(|source| SessionStoreError::Write {
        path: path.to_path_buf(),
        source,
    })
}

fn touch_meta(path: &Path) -> Result<(), SessionStoreError> {
    let now = unix_now();
    let mut meta = read_meta(path).map_err(|source| SessionStoreError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    meta.last_touched = now;
    write_meta(path, &meta)
}

#[cfg(test)]
fn validate_record_length(path: &Path, record_length: u64) -> Result<(), SessionStoreError> {
    if MAX_RECORD_BYTES < record_length {
        Err(SessionStoreError::RecordTooLarge {
            path: path.to_path_buf(),
            record_length,
            maximum: MAX_RECORD_BYTES,
        })
    } else {
        Ok(())
    }
}

fn load_session_events(path: &Path) -> Result<Vec<PersistedSessionEvent>, SessionStoreError> {
    Ok(load_optional_session_events(path)?.unwrap_or_default())
}

fn load_optional_session_events(
    path: &Path,
) -> Result<Option<Vec<PersistedSessionEvent>>, SessionStoreError> {
    match File::open(path) {
        Ok(mut file) => load_session_events_from_file(path, &mut file).map(Some),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(SessionStoreError::Open {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn load_session_events_from_file(
    path: &Path,
    file: &mut File,
) -> Result<Vec<PersistedSessionEvent>, SessionStoreError> {
    let mut events = Vec::new();
    read_cbor_records_from_file(file, path, |record: PersistedSessionEvent| {
        events.push(record);
        Ok(())
    })?;
    for (idx, record) in events.iter().enumerate() {
        let expected = PersistedSessionEventSeq::new(idx as u64);
        if record.seq != expected {
            return Err(SessionStoreError::InvalidSequence {
                path: path.to_path_buf(),
                expected,
                actual: record.seq,
            });
        }
    }
    Ok(events)
}

fn managed_session_append_charge(
    projection: &ManagedSessionProjection,
    record: &PersistedSessionEvent,
    restore: bool,
) -> usize {
    if restore {
        return projection.restore_events.append_charge();
    }
    let charge = projection
        .events
        .append_charge()
        .saturating_add(membership_append_charge(
            &projection.membership,
            &record.event,
        ));
    match &projection.cumulative_membership {
        Some(full) => charge.saturating_add(membership_append_charge(full, &record.event)),
        None => charge,
    }
}

fn membership_append_charge(membership: &SessionMembership, event: &Event) -> usize {
    use tau_proto::peer_consent::PeerDecision;

    use crate::semantic_persistence::fold_memory::{hash_growth, vec_growth};
    match event {
        Event::SessionPeerLaneChanged(c) => {
            use tau_proto::peer_lane::PeerLaneAuthority;
            let l = c.lane();
            l.session.as_str().len()
                + l.peer.as_str().len()
                + l.actor().map_or(0, |id| id.as_str().len())
                + l.assignment.issuer.agent.as_str().len()
                + l.assignment.target.agent.as_str().len()
                + l.assignment
                    .purpose
                    .as_ref()
                    .map_or(0, |p| p.as_str().len())
                + match &l.authority {
                    PeerLaneAuthority::Session { .. } => {
                        l.source().map_or(0, |m| m.agent.as_str().len())
                    }
                    PeerLaneAuthority::Independent { remote_main, .. } => {
                        remote_main.agent.as_str().len()
                    }
                    _ => 0,
                }
                + vec_growth(&membership.peer_lanes, 1)
        }
        Event::SessionPeerConsentChanged(c) if c.decision != PeerDecision::Revoke => {
            let o = &c.offer;
            o.owner.session.as_str().len()
                + o.owner.main.agent.as_str().len()
                + o.peer.session.as_str().len()
                + o.peer.main.agent.as_str().len()
                + vec_growth(&membership.peer_consents, 1)
        }
        Event::SessionChannelRouteChanged(c) if c.assignment.is_some() => {
            let native_strings = c
                .scope
                .installation()
                .iter()
                .chain(c.scope.lineage().iter());
            let scoped_bytes = native_strings
                .map(|s| size_of::<String>() + s.len())
                .sum::<usize>();
            let a = c.assignment.as_ref().expect("assigned");
            scoped_bytes
                + c.locator.as_str().len()
                + c.instance.as_str().len()
                + c.session_id.as_str().len()
                + a.issuer.agent.as_str().len()
                + a.target.agent.as_str().len()
                + a.purpose.as_ref().map_or(0, |p| p.as_str().len())
                + vec_growth(&membership.channel_routes, 1)
        }

        Event::SessionAgentLoaded(loaded) => loaded
            .agent_id
            .as_str()
            .len()
            .saturating_mul(if loaded.main { 2 } else { 1 })
            .saturating_add(hash_growth::<AgentId>(
                membership.loaded_agents.len(),
                membership.loaded_agents.capacity(),
                1,
            )),
        _ => 0,
    }
}

fn read_cbor_records_from_file<T, F>(
    file: &mut impl Read,
    path: &Path,
    mut handle: F,
) -> Result<(), SessionStoreError>
where
    T: for<'de> Deserialize<'de>,
    F: FnMut(T) -> Result<(), SessionStoreError>,
{
    loop {
        let Some(record_length) =
            crate::record_log::read_record_length(file).map_err(|source| {
                SessionStoreError::Read {
                    path: path.to_path_buf(),
                    source,
                }
            })?
        else {
            return Ok(());
        };
        if MAX_RECORD_BYTES < record_length {
            return Err(SessionStoreError::Read {
                path: path.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "record length {record_length} exceeds maximum {MAX_RECORD_BYTES} (likely a corrupt or torn write)"
                    ),
                ),
            });
        }
        let mut record_bytes = vec![0_u8; record_length as usize];
        file.read_exact(&mut record_bytes)
            .map_err(|source| SessionStoreError::Read {
                path: path.to_path_buf(),
                source,
            })?;
        let mut cursor = io::Cursor::new(record_bytes.as_slice());
        let record =
            ciborium::from_reader(&mut cursor).map_err(|source| SessionStoreError::Decode {
                path: path.to_path_buf(),
                source,
            })?;
        if cursor.position() != record_length {
            return Err(SessionStoreError::Read {
                path: path.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "record payload contains trailing bytes",
                ),
            });
        }
        handle(record)?;
    }
}

fn path_still_names_file(path: &Path, opened: &fs::Metadata) -> io::Result<bool> {
    let current = fs::symlink_metadata(path)?;
    if current.file_type().is_symlink() || !current.is_file() {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(opened.dev() == current.dev() && opened.ino() == current.ino())
    }
    #[cfg(not(unix))]
    {
        Ok(opened.len() == current.len() && opened.modified()? == current.modified()?)
    }
}
