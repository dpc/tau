//! Best-effort receipts for manual grants. Never restore a lock from metadata.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tau_proto::{
    AgentId, AgentMetadataKey, CborValue, Event, ExtensionContextReady, ExtensionName,
    HarnessInputMessage, SessionId,
};

use crate::Output;

#[cfg(test)]
mod tests;

/// One loaded owner's workers share this incarnation only. Unload detaches it.
#[derive(Clone, Default)]
struct OwnerGrants(Arc<Mutex<HashMap<PathBuf, AgentMetadataKey>>>);

/// Namespace and owner captured at admission, before a worker can block.
#[derive(Clone)]
pub(crate) struct GrantWriter {
    /// Configured shell and originating session.
    prefix: String,
    /// Agent that acquired the manual reservation.
    agent: AgentId,
    /// Mutable grants specific to this incarnation.
    grants: OwnerGrants,
}

fn prefix(instance: &ExtensionName, session: &SessionId) -> String {
    // Session IDs may be long. Keep even the longest configured name within the
    // key limit.
    let hash = blake3::hash(session.as_str().as_bytes()).to_hex();
    format!("ext_{instance}_grant_{}_", &hash[..32])
}

fn emit(tx: &Output, event: Event) -> bool {
    if let Err(error) = tx.send(HarnessInputMessage::emit_transient(event)) {
        tracing::warn!(%error, "could not publish manual lock advisory state");
        return false;
    }
    true
}

fn retire(tx: &Output, agent_id: AgentId, key: AgentMetadataKey) {
    emit(
        tx,
        Event::AgentMetadataUnsetRequest(tau_proto::AgentMetadataUnset { agent_id, key }),
    );
}

/// Send the same append for a live release and for any later replay of its
/// receipt.
fn send_loss(
    tx: &Output,
    session: &SessionId,
    agent: &AgentId,
    id: &str,
    path: &str,
) -> Option<String> {
    let operation_id = format!("lock-loss:{id}");
    emit(
        tx,
        Event::ExtPassiveContextAppendRequest(tau_proto::ExtPassiveContextAppendRequest {
            kind: tau_proto::PassiveContextKind::DirectoryLockLost,
            inference_activation: false,
            session_id: session.clone(),
            agent_id: agent.clone(),
            operation_id: operation_id.clone(),
            body: format!(
                "Your previous directory update lock for {path:?} is no longer valid. Reacquire it if this work still needs it."
            ),
        }),
    )
    .then_some(operation_id)
}

impl GrantWriter {
    /// Record a successful manual grant before the tool reports success.
    pub(crate) fn acquired(&self, tx: &Output, path: &Path) {
        let key =
            AgentMetadataKey::new(format!("{}{}", self.prefix, tau_shell_interaction::nonce()));
        let mut grants = self.grants.0.lock().expect("owner grants");
        // Only a confirmed unlock retires a recorded grant. Another worker
        // may publish its acquisition after this worker has released the path.
        grants.insert(path.to_owned(), key.clone());
        emit(
            tx,
            Event::AgentMetadataSetRequest(tau_proto::AgentMetadataSet {
                agent_id: self.agent.clone(),
                key,
                value: CborValue::Text(path.display().to_string()),
                mutation_id: None,
                inheritable: false,
            }),
        );
    }

    /// Snapshot before unlock so a late retirement cannot erase a new grant.
    pub(crate) fn key(&self, path: &Path) -> Option<AgentMetadataKey> {
        self.grants
            .0
            .lock()
            .expect("owner grants")
            .get(path)
            .cloned()
    }

    /// Retire only the grant observed before a successful ordinary release.
    pub(crate) fn released(&self, tx: &Output, path: &Path, key: AgentMetadataKey) {
        let mut grants = self.grants.0.lock().expect("owner grants");
        if grants.get(path) == Some(&key) {
            grants.remove(path);
        }
        retire(tx, self.agent.clone(), key);
    }
}

/// Replay snapshots and per-owner readiness withheld only during a pending
/// append.
#[derive(Default)]
pub(crate) struct LockReceipts {
    /// Only currently loaded owner incarnations.
    owners: HashMap<AgentId, OwnerGrants>,
    /// Snapshot and replay metadata, folded until the per-agent boundary.
    replay: HashMap<AgentId, BTreeMap<AgentMetadataKey, String>>,
    /// Passive context acknowledgements in flight, optionally holding replay
    /// readiness.
    pending: HashMap<AgentId, Pending>,
}

struct Pending {
    /// Only replay waits for acknowledgement before initializing context.
    ready: Option<ExtensionContextReady>,
    keys: HashMap<String, AgentMetadataKey>,
    deadline: Instant,
}

impl LockReceipts {
    /// Bind a worker to the current owner incarnation.
    pub(crate) fn writer(
        &mut self,
        instance: &ExtensionName,
        session: &SessionId,
        agent: &AgentId,
    ) -> GrantWriter {
        GrantWriter {
            prefix: prefix(instance, session),
            agent: agent.clone(),
            grants: self.owners.entry(agent.clone()).or_default().clone(),
        }
    }

    /// Detach old workers while retaining durable evidence for the next load.
    pub(crate) fn unload(&mut self, agent: &AgentId) {
        self.owners.remove(agent);
        self.replay.remove(agent);
        self.pending.remove(agent);
    }

    /// Advise a still-loaded owner about manual locks actually removed by
    /// cleanup.
    pub(crate) fn lost(
        &mut self,
        tx: &Output,
        instance: &ExtensionName,
        session: &SessionId,
        agent: &AgentId,
        released: Vec<PathBuf>,
    ) {
        let Some(owner) = self.owners.get(agent) else {
            return;
        };
        let prefix = prefix(instance, session);
        let mut grants = owner.0.lock().expect("owner grants");
        let keys: Vec<_> = released
            .into_iter()
            .filter_map(|path| {
                let key = grants.remove(&path)?;
                let id = key.as_str().strip_prefix(&prefix)?;
                let operation_id = send_loss(tx, session, agent, id, &path.display().to_string())?;
                Some((operation_id, key))
            })
            .collect();
        drop(grants);
        if !keys.is_empty() {
            self.pending
                .entry(agent.clone())
                .or_insert_with(Self::new_pending)
                .keys
                .extend(keys);
        }
    }

    fn new_pending() -> Pending {
        Pending {
            ready: None,
            keys: HashMap::new(),
            deadline: Instant::now() + Duration::from_secs(5),
        }
    }

    /// Collect replayed metadata; check the full session scope at readiness.
    pub(crate) fn restore(&mut self, instance: &ExtensionName, set: &tau_proto::AgentMetadataSet) {
        if !set.inheritable
            && set
                .key
                .as_str()
                .starts_with(&format!("ext_{instance}_grant_"))
            && let CborValue::Text(path) = &set.value
        {
            self.replay
                .entry(set.agent_id.clone())
                .or_default()
                .insert(set.key.clone(), path.clone());
        }
    }

    /// Fold retirement in journal order.
    pub(crate) fn unset(&mut self, unset: &tau_proto::AgentMetadataUnset) {
        if let Some(keys) = self.replay.get_mut(&unset.agent_id) {
            keys.remove(&unset.key);
        }
    }

    /// Send readiness now, or hold it while outstanding notices commit.
    pub(crate) fn ready(
        &mut self,
        tx: &Output,
        instance: &ExtensionName,
        ready: ExtensionContextReady,
    ) -> tau_client::ClientResult<()> {
        let agent = &ready.agent_id;
        if self
            .pending
            .get(agent)
            .is_some_and(|pending| pending.ready.as_ref() == Some(&ready))
        {
            // A synthetic loaded/replay pair may repeat while the append is
            // pending.
            return Ok(());
        }
        let prefix = prefix(instance, &ready.session_id);
        let mut keys = HashMap::new();
        for (key, path) in self.replay.remove(agent).unwrap_or_default() {
            let Some(id) = key.as_str().strip_prefix(&prefix) else {
                continue;
            };
            if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if self.owners.get(agent).is_some_and(|owner| {
                owner
                    .0
                    .lock()
                    .expect("owner grants")
                    .values()
                    .any(|live| live == &key)
            }) {
                continue;
            }
            if self
                .pending
                .get(agent)
                .is_some_and(|pending| pending.keys.values().any(|in_flight| in_flight == &key))
            {
                continue;
            }
            if let Some(operation_id) = send_loss(tx, &ready.session_id, agent, id, &path) {
                keys.insert(operation_id, key);
            }
        }
        if keys.is_empty() && !self.pending.contains_key(agent) {
            return Self::send_ready(tx, ready);
        }
        let pending = self
            .pending
            .entry(agent.clone())
            .or_insert_with(Self::new_pending);
        pending.keys.extend(keys);
        pending.ready = Some(ready);
        Ok(())
    }

    /// Settle one validated harness acknowledgement without retrying the lock.
    pub(crate) fn outcome(
        &mut self,
        tx: &Output,
        result: &tau_proto::ExtPassiveContextAppendResult,
    ) -> tau_client::ClientResult<()> {
        let Some(pending) = self.pending.get_mut(&result.agent_id) else {
            return Ok(());
        };
        let Some(key) = pending.keys.remove(&result.operation_id) else {
            return Ok(());
        };
        match &result.outcome {
            tau_proto::PassiveContextAppendOutcome::Committed => {
                retire(tx, result.agent_id.clone(), key)
            }
            tau_proto::PassiveContextAppendOutcome::Failed { reason } => {
                tracing::warn!(%reason,"manual lock advisory rejected")
            }
        }
        if pending.keys.is_empty() {
            let pending = self.pending.remove(&result.agent_id).expect("pending");
            if let Some(ready) = pending.ready {
                Self::send_ready(tx, ready)?;
            }
        }
        Ok(())
    }

    /// Let affected owners proceed after an intercepted or missing reply.
    pub(crate) fn expire(&mut self, tx: &Output, now: Instant) -> tau_client::ClientResult<()> {
        for (agent, p) in self.pending.extract_if(|_, p| p.deadline <= now) {
            tracing::warn!(%agent, "manual lock advisory unconfirmed");
            if let Some(ready) = p.ready {
                Self::send_ready(tx, ready)?;
            }
        }
        Ok(())
    }
    /// Earliest pending acknowledgement deadline for the manual runtime loop.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending.values().map(|p| p.deadline).min()
    }
    fn send_ready(tx: &Output, ready: ExtensionContextReady) -> tau_client::ClientResult<()> {
        tx.send_checked(HarnessInputMessage::emit_transient(
            Event::ExtensionContextReady(ready),
        ))
    }
}
