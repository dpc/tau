//! One ordered detached worker for startup retention policies.

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, SystemTime};

use tau_core::{AgentPersistenceMode, SessionPersistenceMode};
use tau_proto::SessionId;

use crate::agent_cleanup::AgentCleanupSummary;
use crate::blob_store::BlobStore;
use crate::diagnostic_cleanup::DiagnosticCleanupSummary;
use crate::event::{HarnessCommand, HarnessEvent};
use crate::session_cleanup::SessionCleanupSummary;

/// Immutable startup retention inputs.
#[derive(Clone)]
pub(crate) struct RetentionCleanup {
    /// Central harness event channel used for visible nonfatal warnings.
    pub(crate) harness_tx: Sender<HarnessEvent>,
    /// Actual harness storage boundary; ephemeral sessions still allow
    /// blobs.
    pub(crate) memory_only: bool,
    /// Only the selected local namespace owns cleanup of originals.
    pub(crate) local_blobs: bool,
    /// Independent original-byte blob age policy.
    pub(crate) blob_retention: Option<Duration>,
    /// Tau state root containing the global agent store.
    pub(crate) state_dir: PathBuf,
    /// Canonical durable session root.
    pub(crate) sessions_dir: PathBuf,
    /// Session persistence policy for this harness.
    pub(crate) session_persistence: SessionPersistenceMode,
    /// Agent persistence policy for this harness.
    pub(crate) agent_persistence: AgentPersistenceMode,
    /// Session protected by this startup.
    pub(crate) current_session: SessionId,
    /// Optional whole-session retention.
    pub(crate) session_retention: Option<Duration>,
    /// Optional unreferenced-agent retention.
    pub(crate) agent_retention: Option<Duration>,
    /// Optional diagnostic-file retention.
    pub(crate) diagnostic_retention: Option<Duration>,
}

#[cfg(test)]
thread_local! {
    /// Consume on this fixture thread's next persistent harness startup.
    static INLINE_NEXT_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Finish the next fixture's retention pass before its constructor returns.
#[cfg(test)]
pub(crate) fn finish_next_cleanup_during_startup() {
    INLINE_NEXT_CLEANUP.set(true);
}

/// Starts one ordered opportunistic cleanup pass.
pub(crate) fn spawn_retention_cleanup(cleanup: RetentionCleanup) {
    if cleanup.memory_only {
        return;
    }
    #[cfg(test)]
    if INLINE_NEXT_CLEANUP.replace(false) {
        run_retention_cleanup(cleanup, SystemTime::now());
        return;
    }
    if let Err(error) = thread::Builder::new()
        .name("tau-retention-cleanup".to_owned())
        .spawn(move || run_retention_cleanup(cleanup, SystemTime::now()))
    {
        tracing::warn!(
            target: "tau_harness::retention_cleanup",
            %error,
            "failed to spawn retention cleanup thread"
        );
    }
}

fn run_retention_cleanup(cleanup: RetentionCleanup, now: SystemTime) {
    if !cleanup.memory_only && cleanup.local_blobs {
        let store = BlobStore::new(&cleanup.state_dir);
        let seconds = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let report = store.cleanup_reporting(cleanup.blob_retention, seconds);
        match report.result() {
            Ok(()) | Err(tau_proto::BlobError::Busy) => {}
            Err(error) => {
                tracing::warn!(target: "tau_harness::retention_cleanup", %error, "{report}")
            }
        }
        if report.has_findings() {
            let _ = cleanup.harness_tx.send(HarnessEvent::Command(
                HarnessCommand::BlobCleanupCorruption(report),
            ));
        }
    }
    run_retention_cleanup_with_session_cleanup(
        cleanup,
        now,
        crate::session_cleanup::cleanup_old_sessions_at,
    );
}

fn run_retention_cleanup_with_session_cleanup(
    cleanup: RetentionCleanup,
    now: SystemTime,
    mut cleanup_sessions: impl FnMut(
        PathBuf,
        Duration,
        Vec<SessionId>,
        SystemTime,
    ) -> SessionCleanupSummary,
) {
    let mut failures = 0_u64;
    let mut session_authority_certain = true;
    let agent_retention = cleanup
        .agent_retention
        .filter(|_| cleanup.agent_persistence.is_durable());
    // Agent eligibility depends on durable session references even when this
    // harness does not persist its own sessions.
    if cleanup.session_persistence.is_durable() || agent_retention.is_some() {
        let session_staging =
            crate::session_cleanup::finalize_detached_sessions(&cleanup.sessions_dir);
        failures += u64::from(session_staging.is_err());
        if let Err(error) = session_staging {
            session_authority_certain = false;
            tracing::warn!(target: "tau_harness::retention_cleanup", %error, "failed to finalize detached sessions");
        }
    }
    let agents_dir = cleanup.state_dir.join("agents");
    let mut agents = if cleanup.agent_persistence.is_durable() {
        crate::agent_cleanup::finalize_detached_agents(&agents_dir)
    } else {
        AgentCleanupSummary::default()
    };
    let mut sessions = SessionCleanupSummary::default();
    let mut diagnostics = DiagnosticCleanupSummary::default();
    if cleanup.session_persistence.is_durable()
        && let Some(retention) = cleanup.session_retention
    {
        sessions = cleanup_sessions(
            cleanup.sessions_dir.clone(),
            retention,
            vec![cleanup.current_session.clone()],
            now,
        );
        session_authority_certain &= sessions.failures == 0;
    }
    if session_authority_certain && let Some(retention) = agent_retention {
        let current = crate::agent_cleanup::cleanup_agents(
            &agents_dir,
            &cleanup.sessions_dir,
            retention,
            now,
        );
        agents.scanned += current.scanned;
        agents.skipped_locked += current.skipped_locked;
        agents.skipped_referenced += current.skipped_referenced;
        agents.skipped_invalid += current.skipped_invalid;
        agents.detached += current.detached;
        agents.removed += current.removed;
        agents.failures += current.failures;
    }
    if cleanup.session_persistence.is_durable()
        && let Some(retention) = cleanup.diagnostic_retention
    {
        diagnostics = crate::diagnostic_cleanup::cleanup_diagnostics_at(
            &cleanup.sessions_dir,
            retention,
            now,
            &[cleanup.current_session],
        );
    }
    failures += agents.failures + sessions.failures + diagnostics.failures;
    tracing::info!(
        target: "tau_harness::retention_cleanup",
        sessions_scanned = sessions.scanned,
        sessions_detached = sessions.detached,
        sessions_removed = sessions.removed,
        agents_scanned = agents.scanned,
        agents_skipped_locked = agents.skipped_locked,
        agents_skipped_referenced = agents.skipped_referenced,
        agents_skipped_invalid = agents.skipped_invalid,
        agents_detached = agents.detached,
        agents_removed = agents.removed,
        diagnostics_scanned = diagnostics.scanned,
        diagnostics_removed = diagnostics.removed,
        failures,
        "startup retention cleanup finished"
    );
}
