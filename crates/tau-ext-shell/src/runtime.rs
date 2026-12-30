//! Runtime state and reader-loop dispatch after the ext-shell handshake.

use crate::tools as path_crate_tools;

#[cfg(test)]
mod tests;
mod user_interaction;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use tau_proto::skill_catalog::{CatalogTarget, SkillRead, SkillReadError, SkillReadReply};
use tau_proto::{
    CborValue, Event, ExtensionContextReady, HarnessInputMessage, ToolResult, ToolResultKind,
};
use tau_skills::owned_catalog::OwnedCatalog;
use tracing::debug;

use super::{
    DiscoverySourcePolicy, UiShellScheduleContext, UiShellShutdownGenerationCounter,
    apply_started_cwd_metadata, apply_working_directory, cwd_context_event, dir_lock_tool_spec,
    dispatch_action_invoke, invalid_cwd_context_event, is_shell_tool, schedule_tool_started,
    schedule_ui_shell_command, send_identity_failure, send_ui_shell_saturated_failure,
    with_lock_wait_duration,
};
use crate::Output;
use crate::blob_transfer::BlobTransferManager;
use crate::config::ExtConfig;
use crate::cwd_state::{CwdState, WorkdirSnapshot};
use crate::dir_lock::DirLockManager;
#[cfg(unix)]
use crate::forwarding::{Projection, blobs};
use crate::scheduler::WorkScheduler;
use crate::tool_lifecycle::{AgentRetirement, CancelOutcome, ToolCancellationState};

#[derive(Clone, Copy)]
enum StartupCwdSource {
    Process,
    #[cfg(any(test, feature = "echo-agent"))]
    Fixture,
}

pub(super) struct ShellRuntime {
    /// Prospective manual grants and in-flight owner advisories.
    pub(super) lock_receipts: crate::lock_receipts::LockReceipts,
    /// Configured instance plus a fresh process incarnation, never persisted.
    interaction_target: tau_shell_interaction::Target,
    /// Endpoint-owned admission tombstones and active command snapshots.
    user_commands: Arc<Mutex<crate::user_shell_output::UserCommandRegistry>>,
    config: ExtConfig,
    /// Live provider watches and the receiving shell’s private endpoints.
    #[cfg(unix)]
    forwarding: Option<Projection>,
    /// Independent known-key blob projection and reply routing.
    #[cfg(unix)]
    blob_projection: blobs::Projection,
    /// Whether session discovery may read process HOME and working-directory
    /// inputs.
    discovery_policy: DiscoverySourcePolicy,
    /// Whether Configure admitted source-owned catalog transport.
    pub(super) catalog_support: bool,
    /// Owner-local project files indexed by the load that produced them.
    discovery_sources: HashMap<tau_proto::AgentId, Option<tau_skills::owned_catalog::OwnedCatalog>>,
    /// Session baseline may remain in use independently of agent replacements.
    session_catalog: Option<tau_skills::owned_catalog::OwnedCatalog>,
    /// At most one uncommitted declaration per target. Preserve the previous
    /// accepted registry until the matching installation acknowledgement.
    staged_catalogs: HashMap<Option<tau_proto::AgentId>, OwnedCatalog>,
    /// Highest scan admitted for each current initialization, including
    /// failures.
    latest_scan: HashMap<tau_proto::AgentId, u64>,
    /// Ordered direct calls, parked outside scheduler worker lanes.
    orders: crate::response_order::Orders,
    /// Whether Configure confirmed support for response phase metadata.
    pub(super) ordered_starts: bool,
    /// Whether the connected harness selects terminal report views.
    pub(super) tool_views: bool,
    scheduler: Option<WorkScheduler>,
    tx: Output,
    /// Shared pre-effect and active cancellation state for model tool calls.
    cancellation: ToolCancellationState,
    running_ui_commands: Arc<Mutex<HashMap<tau_proto::ShellCommandId, mpsc::Sender<()>>>>,
    shutdown_generation_counter: Arc<UiShellShutdownGenerationCounter>,
    lock_manager: DirLockManager,
    cwd_state: CwdState,
    /// Identifies whether startup cwd comes from the process or a test fixture,
    /// so production freezes the process cwd only after initial configuration.
    startup_cwd_source: StartupCwdSource,
    start_agent_owners: HashMap<String, tau_proto::AgentId>,
    /// Immutable session identity observed from the first lifecycle fact.
    bound_session_id: Option<tau_proto::SessionId>,
    runtime_started: bool,
    /// Main-loop-owned shared blob transfers.
    blob_transfers: BlobTransferManager,
}

impl ShellRuntime {
    /// Connects worker-side checked-output failures to the manual policy loop.
    pub(super) fn install_waker(&self, waker: tau_client::ManualRuntimeWaker) {
        self.tx.install_waker(waker.clone());
        self.blob_transfers.install_waker(waker);
    }

    /// Propagates the first checked-output failure observed by a worker.
    pub(super) fn take_mandatory_output_failure(&self) -> tau_client::ClientResult<()> {
        self.tx.take_mandatory_failure()
    }

    /// Creates a production runtime that freezes the process startup cwd during
    /// initial configuration.
    #[cfg(any(test, feature = "echo-agent"))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new(
        tx: Output,
        config: ExtConfig,
        discovery_policy: DiscoverySourcePolicy,
    ) -> Self {
        Self::new_with_blobs(
            tx,
            BlobTransferManager::unavailable(),
            config,
            discovery_policy,
        )
    }

    /// Creates a production runtime with a live Blob RPC writer.
    pub(super) fn new_with_blobs(
        tx: Output,
        blob_transfers: BlobTransferManager,
        config: ExtConfig,
        discovery_policy: DiscoverySourcePolicy,
    ) -> Self {
        Self::new_with_cwd_state(
            tx,
            config,
            discovery_policy,
            CwdState::new(),
            StartupCwdSource::Process,
            blob_transfers,
        )
    }

    #[cfg(any(test, feature = "echo-agent"))]
    /// Creates a fixture runtime with a test-owned startup cwd instead of
    /// reading the process cwd.
    pub(super) fn new_for_test_harness(
        tx: Output,
        config: ExtConfig,
        discovery_policy: DiscoverySourcePolicy,
        fixture_cwd: PathBuf,
    ) -> Self {
        Self::new_with_cwd_state(
            tx,
            config,
            discovery_policy,
            CwdState::new_with_startup_cwd(fixture_cwd),
            StartupCwdSource::Fixture,
            BlobTransferManager::unavailable(),
        )
    }

    fn new_with_cwd_state(
        tx: Output,
        config: ExtConfig,
        discovery_policy: DiscoverySourcePolicy,
        cwd_state: CwdState,
        startup_cwd_source: StartupCwdSource,
        blob_transfers: BlobTransferManager,
    ) -> Self {
        Self {
            #[cfg(unix)]
            forwarding: None,
            #[cfg(unix)]
            blob_projection: Default::default(),
            lock_receipts: Default::default(),
            interaction_target: tau_shell_interaction::Target {
                instance: "unconfigured".parse().expect("static instance"),
                nonce: tau_shell_interaction::nonce(),
            },
            user_commands: Arc::default(),
            config,
            discovery_policy,
            discovery_sources: HashMap::new(),
            session_catalog: None,
            staged_catalogs: HashMap::new(),
            latest_scan: HashMap::new(),
            catalog_support: false,
            orders: Default::default(),
            ordered_starts: false,
            tool_views: false,
            scheduler: Some(WorkScheduler::new(Default::default())),
            tx,
            cancellation: ToolCancellationState::default(),
            running_ui_commands: Arc::new(Mutex::new(HashMap::new())),
            shutdown_generation_counter: Arc::new(UiShellShutdownGenerationCounter::default()),
            lock_manager: DirLockManager::default(),
            cwd_state,
            startup_cwd_source,
            start_agent_owners: HashMap::new(),
            bound_session_id: None,
            runtime_started: false,
            blob_transfers,
        }
    }

    fn scheduler(&self) -> tau_client::ClientResult<&WorkScheduler> {
        self.scheduler
            .as_ref()
            .ok_or_else(|| tau_client::ClientError::handler("shell scheduler is shut down"))
    }

    fn send(&self, message: HarnessInputMessage) -> tau_client::ClientResult<()> {
        self.tx.send(message)
    }

    pub(super) fn shutdown(&mut self) {
        // Retire effects before releasing capacity that can wake workers.
        self.cancellation.lifecycles.prepare_shutdown();
        self.orders.revoke_barriers();
        self.orders = Default::default();
        #[cfg(unix)]
        self.forwarding.take();
        #[cfg(unix)]
        self.cancellation.sockets.clear();
        #[cfg(unix)]
        self.blob_projection.stop();
        self.blob_transfers.shutdown();
        self.shutdown_generation_counter.advance();
        // Dir-lock waiters must be woken before the scheduler is dropped,
        // because scheduler drop joins workers that may be blocked on locks.
        #[cfg(test)]
        self.cancellation.lifecycles.test_before_lock_sweep();
        self.lock_manager.shutdown();
        if let Some(scheduler) = &self.scheduler {
            scheduler.cancel_all_queued();
        }
        let running = self
            .cancellation
            .running_calls
            .lock()
            .expect("running call registry lock poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for cancel_tx in running {
            let _ = cancel_tx.send(());
        }
        let running_ui = self
            .running_ui_commands
            .lock()
            .expect("running ui shell registry lock poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for cancel_tx in running_ui {
            let _ = cancel_tx.send(());
        }
        self.cwd_state.take_all_pending_workdirs();
    }

    pub(super) fn final_shutdown(&mut self) {
        self.shutdown();
        drop(self.scheduler.take());
    }

    pub(super) fn apply_config(
        &mut self,
        instance_name: tau_proto::ExtensionName,
        tool_prefix: Option<tau_proto::ToolNamePrefix>,
        mut cfg: ExtConfig,
    ) -> tau_client::ClientResult<()> {
        if self.runtime_started
            && (cfg.socket_publish != self.config.socket_publish
                || cfg.socket_forward != self.config.socket_forward)
        {
            return Err(tau_client::ClientError::handler(
                "changing socket policy requires shell restart",
            ));
        }
        let previous_allowlist_prompt = self.config.shell.allowlist_prompt_fragment();
        if cfg.working_directory.is_none() {
            cfg.working_directory = self.config.working_directory.clone();
        }
        self.interaction_target.instance = instance_name.clone();
        self.cwd_state.set_instance_name(instance_name);
        self.cwd_state.set_context_label(tool_prefix.as_ref());
        if let Err(message) = apply_working_directory(&self.config, &cfg, self.runtime_started) {
            return Err(tau_client::ClientError::handler(message));
        }
        if matches!(self.startup_cwd_source, StartupCwdSource::Process) {
            self.cwd_state
                .freeze_process_startup_cwd()
                .map_err(tau_client::ClientError::handler)?;
        }
        if let Err(message) = self.lock_manager.configure(&cfg.dir_lock) {
            return Err(tau_client::ClientError::handler(message));
        }

        let dir_lock_was_enabled = self.config.dir_lock.enable;
        let dir_lock_changed = dir_lock_was_enabled != cfg.dir_lock.enable;
        let dir_lock_disabling = dir_lock_was_enabled && !cfg.dir_lock.enable;
        #[cfg(unix)]
        if self.config.forwarded_providers == cfg.forwarded_providers {
            cfg.shell
                .forwarded_root
                .clone_from(&self.config.shell.forwarded_root);
        } else {
            self.forwarding = Projection::start(&self.tx, &cfg.forwarded_providers)?;
            cfg.shell.forwarded_root = self.forwarding.as_ref().map(|p| p.root.clone());
        }
        #[cfg(unix)]
        {
            cfg.shell.blob_socket = self
                .blob_projection
                .configure(&self.tx, cfg.forward_blobs)?;
        }
        #[cfg(not(unix))]
        if !cfg.forwarded_providers.is_empty() || cfg.forward_blobs {
            return Err(tau_client::ClientError::handler(
                "shell forwarding requires Unix",
            ));
        }
        self.config = cfg;
        if dir_lock_disabling {
            self.orders.revoke_barriers();
            self.cancellation.lifecycles.revoke_manual_admissions();
            let _ = self.lock_manager.disable();
        }
        if dir_lock_changed || self.ordered_starts {
            self.tx
                .register_local_tool(tau_proto::ToolRegistrationDeclared {
                    tool: dir_lock_tool_spec(self.config.dir_lock.enable, self.ordered_starts),
                    tool_group: Some(tau_proto::ToolGroup {
                        name: tau_proto::ToolGroupName::new("shell"),
                        prompt_fragment: None,
                    }),
                    prompt_fragment: None,
                })?;
        }
        let allowlist_prompt = self.config.shell.allowlist_prompt_fragment();
        if previous_allowlist_prompt != allowlist_prompt {
            self.tx
                .publish_prompt_fragment(crate::shell_allowlist_prompt_fragment(
                    allowlist_prompt.unwrap_or_default(),
                ))?;
        }
        tracing::info!(
            target: "tau_ext_shell",
            directory_locking = self.config.dir_lock.enable,
            "shell configured"
        );
        Ok(())
    }

    /// Propagates the immutable harness blob policy to worker preparation.
    pub(super) fn configure_blob_limits(&mut self, limits: tau_proto::BlobLimits) {
        self.blob_transfers.configure_limits(limits);
    }

    pub(super) fn handle_event(
        &mut self,
        event: Event,
        is_replay: bool,
    ) -> tau_client::ClientResult<()> {
        self.runtime_started = true;
        match event {
            Event::AgentStarted(started) => {
                apply_started_cwd_metadata(started, &self.tx, &self.cwd_state, is_replay)?;
            }
            Event::ToolStarted(invoke) => {
                let local_tool_name = invoke.tool_name.clone();
                self.handle_tool_started(invoke, &local_tool_name, is_replay)?;
            }
            Event::SessionStarted(started) => {
                match self.bound_session_id.as_ref() {
                    Some(bound) if bound != &started.session_id => {
                        return Err(tau_client::ClientError::handler(format!(
                            "immutable session mismatch: expected `{bound}`, received `{}`",
                            started.session_id
                        )));
                    }
                    Some(_) => return Ok(()),
                    None => self.bound_session_id = Some(started.session_id.clone()),
                }
                self.blob_transfers.bind_session(started.session_id.clone());
                #[cfg(unix)]
                self.blob_projection.bind(started.session_id.clone());
                self.publish_session_catalog(started.session_id)?;
            }
            #[cfg(unix)]
            Event::AgentRuntimeUnavailable(lost) => {
                self.cancellation.sockets.retire(&lost.agent_id)
            }
            Event::SessionAgentLoaded(loaded) => {
                #[cfg(unix)]
                self.cancellation.sockets.retire(&loaded.agent_id);
                self.cwd_state.set_pending_ready(
                    loaded.agent_id,
                    loaded.session_id,
                    loaded.agent_initialization_id,
                );
            }
            Event::SessionAgentUnloaded(unloaded) => {
                if !is_replay {
                    self.handle_session_agent_unloaded(unloaded);
                }
            }
            Event::AgentMetadataSet(set) => self.handle_agent_metadata_set(set, is_replay)?,
            Event::AgentMetadataUnset(unset) => {
                self.handle_agent_metadata_unset(unset, is_replay)?
            }
            Event::AgentReplayComplete(done) => self.handle_agent_replay_complete(done)?,
            Event::HarnessAgentDiscoveryRefreshRequested(request) if !is_replay => {
                self.handle_discovery_refresh(request)?;
            }
            Event::HarnessAgentContextInitialized(context) if !is_replay => {
                self.handle_discovery_installed(context)?;
            }
            Event::SessionShutdown(shutdown) => {
                if self.bound_session_id.as_ref() != Some(&shutdown.session_id) {
                    return Err(tau_client::ClientError::handler(
                        "session shutdown does not match immutable binding",
                    ));
                }
                self.shutdown_session();
            }
            Event::StartAgentAccepted(accepted) => {
                self.start_agent_owners
                    .insert(accepted.query_id, accepted.agent_id);
            }
            Event::StartAgentResult(result) => self.handle_start_agent_result(result),
            Event::ActionInvoke(invoke) => {
                #[cfg(test)]
                if invoke.action_id == "test.saturate-optional-output" {
                    for _ in 0..70 {
                        let _ = self.send(HarnessInputMessage::emit(dispatch_action_invoke(
                            invoke.clone(),
                            &self.lock_manager,
                        )));
                    }
                    return Ok(());
                }
                self.send(HarnessInputMessage::emit(dispatch_action_invoke(
                    invoke,
                    &self.lock_manager,
                )))?;
            }
            Event::ToolCancelRequest(request) => self.handle_tool_cancel_request(request),
            // Historical typed user-shell events are data only. New commands
            // enter through the live, nonce-targeted custom protocol.
            Event::UiShellCommand(_) => {}
            _ => {}
        }
        Ok(())
    }

    fn handle_tool_started(
        &mut self,
        invoke: tau_proto::ToolStarted,
        local_tool_name: &tau_proto::ToolName,
        is_replay: bool,
    ) -> tau_client::ClientResult<()> {
        if is_replay || !is_shell_tool(local_tool_name.as_str()) {
            return Ok(());
        }
        let start = crate::response_order::Start {
            cwd: self.cwd_state.snapshot(&invoke.agent_id),
            invoke,
            local: local_tool_name.clone(),
        };
        if let Some((start, tx)) = self.orders.admit(start, &self.tx) {
            self.schedule_start(start, tx)?;
        }
        Ok(())
    }

    /// Release newly runnable phases after worker and metadata completions.
    pub(super) fn drain_ordered_starts(&mut self) -> tau_client::ClientResult<()> {
        for (start, tx) in self.orders.drain(&self.cwd_state, &self.tx) {
            self.schedule_start(start, tx)?;
        }
        Ok(())
    }

    fn schedule_start(
        &mut self,
        start: crate::response_order::Start,
        mut tx: Output,
    ) -> tau_client::ClientResult<()> {
        let crate::response_order::Start {
            invoke,
            local: local_tool_name,
            cwd,
        } = start;
        if !self.tool_views {
            tx.legacy_view = Some(tau_proto::ToolReportView::for_legacy_call(&invoke));
        }
        if local_tool_name.as_str() == crate::dir_lock::DIR_LOCK_TOOL_NAME
            && let Some(session) = &self.bound_session_id
        {
            tx.grant_writer = Some(self.lock_receipts.writer(
                &self.interaction_target.instance,
                session,
                &invoke.agent_id,
            ));
        }
        if let Err(error) = schedule_tool_started(
            (invoke, &local_tool_name, Some(cwd)),
            self.scheduler()?,
            &tx,
            self.config.clone(),
            self.lock_manager.clone(),
            self.cancellation.clone(),
            self.cwd_state.clone(),
            self.blob_transfers.control(),
        ) {
            let (identity, failure) = *error;
            let _ = send_identity_failure(identity, failure, &self.tx);
        }
        Ok(())
    }

    pub(super) fn handle_scoped_tool_started(
        &mut self,
        invoke: tau_proto::ToolStarted,
        local_tool_name: &tau_proto::ToolName,
    ) -> tau_client::ClientResult<()> {
        self.runtime_started = true;
        self.handle_tool_started(invoke, local_tool_name, false)
    }

    fn handle_session_agent_unloaded(&mut self, unloaded: tau_proto::SessionAgentUnloaded) {
        #[cfg(unix)]
        self.cancellation.sockets.retire(&unloaded.agent_id);
        drop(self.orders.retire(&unloaded.agent_id));
        self.cancel_user_commands_for_agent(&unloaded.agent_id);
        self.retire_locks(&unloaded.agent_id, AgentRetirement::Unloaded);
        self.lock_receipts.unload(&unloaded.agent_id);
        if let Some(scheduler) = &self.scheduler {
            scheduler.cancel_agent(&unloaded.agent_id);
        }
        self.cwd_state.unset(&unloaded.agent_id);
        self.cwd_state.take_pending_ready(&unloaded.agent_id);
        self.cwd_state.remove_initialization(&unloaded.agent_id);
        self.discovery_sources.remove(&unloaded.agent_id);
        self.latest_scan.remove(&unloaded.agent_id);
        self.staged_catalogs
            .remove(&Some(unloaded.agent_id.clone()));
        self.cwd_state
            .take_pending_workdir_result(&unloaded.agent_id);
        self.start_agent_owners
            .retain(|_, agent_id| agent_id != &unloaded.agent_id);
    }

    fn handle_agent_metadata_set(
        &mut self,
        set: tau_proto::AgentMetadataSet,
        is_replay: bool,
    ) -> tau_client::ClientResult<()> {
        if is_replay {
            self.lock_receipts
                .restore(&self.interaction_target.instance, &set);
        }
        if set.key != self.cwd_state.key() {
            return Ok(());
        }
        if self.cwd_state.is_replay_failed(&set.agent_id) {
            return Ok(());
        }
        if let CborValue::Text(path) = set.value {
            self.handle_text_cwd_metadata_set(
                set.agent_id,
                PathBuf::from(path),
                set.mutation_id.as_ref(),
                is_replay,
            )
        } else {
            self.handle_invalid_cwd_metadata_set(set.agent_id, set.mutation_id.as_ref(), is_replay)
        }
    }

    fn handle_text_cwd_metadata_set(
        &mut self,
        agent_id: tau_proto::AgentId,
        cwd: PathBuf,
        mutation_id: Option<&tau_proto::AgentMetadataMutationId>,
        is_replay: bool,
    ) -> tau_client::ClientResult<()> {
        if !self
            .cwd_state
            .set_metadata_text(agent_id.clone(), cwd.clone())
        {
            return self.handle_invalid_cwd_metadata_set(agent_id, mutation_id, is_replay);
        }
        if is_replay {
            return Ok(());
        }
        if let Some((session_id, initialization_id)) = self.cwd_state.initialization(&agent_id) {
            self.tx
                .send_checked(HarnessInputMessage::emit_transient(cwd_context_event(
                    session_id,
                    agent_id.clone(),
                    initialization_id,
                    &cwd,
                    &self.cwd_state,
                )))?;
        }
        let pending_workdir =
            self.cwd_state
                .committed_pending_workdir_result(&agent_id, &cwd, mutation_id);
        // Loaded agents settle only after the correlated replacement is
        // durable. The old direct path remains for standalone
        // fixture/tool lifecycles.
        if !self.discovery_sources.contains_key(&agent_id) {
            self.complete_pending_workdir_after_text_metadata(pending_workdir, &cwd)?;
        }
        self.publish_ready_if_pending(agent_id)
    }

    fn complete_pending_workdir_after_text_metadata(
        &self,
        pending_workdir: Option<crate::cwd_state::CompletedPendingWorkdir>,
        cwd: &Path,
    ) -> tau_client::ClientResult<()> {
        if let Some(pending_workdir) = pending_workdir {
            let call_id = pending_workdir.identity.call_id.clone();
            let event = if pending_workdir.cancel_requested {
                Event::ToolCancelled(tau_proto::ToolCancelled {
                    output: None,
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: pending_workdir.identity.call_id,
                    tool_name: pending_workdir.identity.wire_tool_name,
                    tool_type: tau_proto::ToolType::Function,
                    display: Some(crate::display::cancelled(&pending_workdir.identity.label)),
                })
            } else if pending_workdir.matched_request {
                let output =
                    path_crate_tools::workdir::output(cwd, pending_workdir.report_canonical_path);
                Event::ToolResult(ToolResult {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: pending_workdir.identity.call_id,
                    tool_name: pending_workdir.identity.wire_tool_name,
                    tool_type: tau_proto::ToolType::Function,
                    result: output.result,
                    provider_content: Vec::new(),
                    kind: ToolResultKind::Final,
                    display: Some(output.display),
                    originator: pending_workdir.identity.originator,
                })
            } else {
                Event::ToolError(tau_proto::ToolError {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: pending_workdir.identity.call_id,
                    tool_name: pending_workdir.identity.wire_tool_name,
                    tool_type: tau_proto::ToolType::Function,
                    message: "workdir-commit-mismatch".to_owned(),
                    details: Some(tau_proto::ToolOutput::new().body(format!(
                            "committed cwd metadata did not match requested cwd; cwd changed to {}",
                            cwd.display()
                        )).into_cbor().expect("valid workdir commit diagnostic")),
                    display: Some(crate::display::workdir_error(&pending_workdir.identity.label)),
                    originator: pending_workdir.identity.originator,
                })
            };
            self.tx.report_tool_terminal(with_lock_wait_duration(
                event,
                pending_workdir.lock_wait_duration_seconds,
            ))?;
            self.cwd_state.take_pending_workdir_by_call(&call_id);
        }
        Ok(())
    }

    fn handle_invalid_cwd_metadata_set(
        &mut self,
        agent_id: tau_proto::AgentId,
        mutation_id: Option<&tau_proto::AgentMetadataMutationId>,
        is_replay: bool,
    ) -> tau_client::ClientResult<()> {
        self.cwd_state.set_invalid(agent_id.clone());
        if is_replay {
            return Ok(());
        }
        if let Some((session_id, initialization_id)) = self.cwd_state.initialization(&agent_id) {
            self.tx.send_checked(HarnessInputMessage::emit_transient(
                invalid_cwd_context_event(
                    session_id,
                    agent_id.clone(),
                    initialization_id,
                    &self.cwd_state,
                ),
            ))?;
        }
        if let Some(pending) = self
            .cwd_state
            .invalid_pending_workdir_result(&agent_id, mutation_id)
            && !self.discovery_sources.contains_key(&agent_id)
        {
            self.send_pending_workdir_error(
                pending,
                "committed workdir metadata is malformed; workdir setter was superseded",
            )?;
        }
        self.publish_ready_if_pending(agent_id)
    }

    fn handle_agent_metadata_unset(
        &mut self,
        unset: tau_proto::AgentMetadataUnset,
        is_replay: bool,
    ) -> tau_client::ClientResult<()> {
        self.lock_receipts.unset(&unset);
        if unset.key != self.cwd_state.key() {
            return Ok(());
        }
        if self.cwd_state.is_replay_failed(&unset.agent_id) {
            return Ok(());
        }
        self.cwd_state.unset(&unset.agent_id);
        if is_replay {
            return Ok(());
        }
        if let Ok(cwd) = self.cwd_state.process_default() {
            self.tx.send_checked(HarnessInputMessage::emit_transient(
                Event::AgentMetadataSetRequest(tau_proto::AgentMetadataSet {
                    agent_id: unset.agent_id,
                    key: self.cwd_state.key(),
                    value: CborValue::Text(cwd.display().to_string()),
                    mutation_id: None,
                    inheritable: true,
                }),
            ))?;
        }
        Ok(())
    }

    /// Fail the connection for a refused readiness prerequisite; a refused
    /// explicit setter only fails its own call.
    pub(crate) fn handle_metadata_set_rejected(
        &self,
        rejection: &tau_proto::AgentMetadataSetRejected,
    ) -> tau_client::ClientResult<()> {
        if self.cwd_state.rejects_default_write(rejection) {
            return Err(tau_client::ClientError::handler(format!(
                "initial cwd write rejected for {}: {}",
                rejection.agent_id, rejection.error
            )));
        }
        if let Some(pending) = self.cwd_state.rejected_pending_workdir_result(rejection) {
            self.send_pending_workdir_error(pending, &rejection.error)?;
        }
        Ok(())
    }

    fn send_pending_workdir_error(
        &self,
        pending: crate::cwd_state::CompletedPendingWorkdir,
        message: &str,
    ) -> tau_client::ClientResult<()> {
        let call_id = pending.identity.call_id.clone();
        let event = if pending.cancel_requested {
            Event::ToolCancelled(tau_proto::ToolCancelled {
                output: None,
                captured_output: None,
                presentation: Default::default(),
                call_id: pending.identity.call_id,
                tool_name: pending.identity.wire_tool_name,
                tool_type: tau_proto::ToolType::Function,
                display: Some(crate::display::cancelled(&pending.identity.label)),
            })
        } else {
            Event::ToolError(tau_proto::ToolError {
                captured_output: None,
                presentation: Default::default(),
                call_id: pending.identity.call_id,
                tool_name: pending.identity.wire_tool_name,
                tool_type: tau_proto::ToolType::Function,
                message: "workdir-commit-failed".to_owned(),
                details: Some(
                    tau_proto::ToolOutput::new()
                        .body(message)
                        .into_cbor()
                        .expect("valid workdir commit diagnostic"),
                ),
                display: Some(crate::display::workdir_error(&pending.identity.label)),
                originator: pending.identity.originator,
            })
        };
        self.tx.report_tool_terminal(event)?;
        self.cwd_state.take_pending_workdir_by_call(&call_id);
        Ok(())
    }

    fn publish_ready_if_pending(
        &mut self,
        agent_id: tau_proto::AgentId,
    ) -> tau_client::ClientResult<()> {
        if let Some((session_id, agent_initialization_id)) =
            self.cwd_state.take_pending_ready(&agent_id)
        {
            self.lock_receipts.ready(
                &self.tx,
                &self.interaction_target.instance,
                ExtensionContextReady {
                    session_id,
                    agent_id,
                    agent_initialization_id,
                },
            )?;
        }
        Ok(())
    }

    /// Release any initialization whose passive acknowledgement went missing.
    pub(super) fn expire_lock_advisories(&mut self) -> tau_client::ClientResult<()> {
        self.lock_receipts.expire(&self.tx, Instant::now())
    }

    fn handle_agent_replay_complete(
        &mut self,
        done: tau_proto::AgentReplayComplete,
    ) -> tau_client::ClientResult<()> {
        let Some((session_id, initialization_id)) = self.cwd_state.pending_ready(&done.agent_id)
        else {
            return Ok(());
        };
        if done.error.is_some() {
            self.cwd_state.take_pending_ready(&done.agent_id);
            self.cwd_state.set_replay_failed(done.agent_id);
            return Ok(());
        }
        #[cfg(unix)]
        if self.config.socket_forward || self.config.socket_publish {
            self.cancellation.sockets.loaded(done.agent_id.clone());
        }
        self.discovery_sources.insert(done.agent_id.clone(), None);
        self.latest_scan.remove(&done.agent_id);
        self.staged_catalogs.remove(&Some(done.agent_id.clone()));
        let cwd = match self.cwd_state.snapshot(&done.agent_id) {
            Ok(WorkdirSnapshot::Valid(cwd)) => Ok(cwd),
            Ok(_) => Err("remembered cwd is malformed or replay failed".to_owned()),
            Err(error) => Err(error),
        };
        self.publish_current_discovery(
            session_id.clone(),
            done.agent_id.clone(),
            initialization_id.clone(),
            cwd,
            None,
            true,
        )?;
        if let Some(cwd) = self.cwd_state.get(&done.agent_id) {
            self.tx
                .send_checked(HarnessInputMessage::emit_transient(cwd_context_event(
                    session_id.clone(),
                    done.agent_id.clone(),
                    initialization_id.clone(),
                    &cwd,
                    &self.cwd_state,
                )))?;
            return self.publish_ready_if_pending(done.agent_id);
        }
        if self.cwd_state.is_invalid(&done.agent_id) {
            self.tx.send_checked(HarnessInputMessage::emit_transient(
                invalid_cwd_context_event(
                    session_id.clone(),
                    done.agent_id.clone(),
                    initialization_id.clone(),
                    &self.cwd_state,
                ),
            ))?;
            return self.publish_ready_if_pending(done.agent_id);
        }
        let Ok(cwd) = self.cwd_state.process_default() else {
            self.cwd_state.take_pending_ready(&done.agent_id);
            return Ok(());
        };
        self.tx.send_checked(HarnessInputMessage::emit_transient(
            Event::AgentMetadataSetRequest(tau_proto::AgentMetadataSet {
                mutation_id: Some(self.cwd_state.start_default_write(&done.agent_id)),
                agent_id: done.agent_id,
                key: self.cwd_state.key(),
                value: CborValue::Text(cwd.display().to_string()),
                inheritable: true,
            }),
        ))
    }

    pub(super) fn accept_catalog(&mut self, id: tau_proto::skill_catalog::CatalogId) {
        let key = self
            .staged_catalogs
            .iter()
            .find_map(|(key, owner)| (owner.declaration().id == id).then(|| key.clone()));
        if let Some(key) = key
            && let Some(owner) = self.staged_catalogs.remove(&key)
        {
            match key {
                Some(agent) => {
                    self.discovery_sources.insert(agent, Some(owner));
                }
                None => self.session_catalog = Some(owner),
            }
        }
    }

    /// Answer through the current connection's installed catalogs only.
    pub(super) fn handle_skill_read(&self, request: SkillRead) -> tau_client::ClientResult<()> {
        let reply = self
            .session_catalog
            .iter()
            .chain(self.discovery_sources.values().flatten())
            .find(|owner| owner.declaration().id == request.catalog)
            .map_or(
                SkillReadReply {
                    request,
                    outcome: Err(SkillReadError::UnknownCatalog),
                },
                |owner| owner.read(request),
            );
        self.tx
            .send_checked(HarnessInputMessage::SkillReadReply(Box::new(reply)))
    }

    fn scan_catalog(
        &self,
        target: CatalogTarget,
        cwd: Option<&Path>,
    ) -> Result<(Option<OwnedCatalog>, Vec<tau_proto::DiscoveryAgentsFile>), String> {
        let enabled = self.discovery_policy.reads_environment();
        let cwd = cwd.filter(|_| enabled);
        let home = dirs::home_dir();
        if !self.catalog_support {
            let owner = OwnedCatalog::scan(
                target,
                &[],
                tau_skills::instructions::project_agents_roots(cwd, home.as_deref()),
            )
            .map_err(|failure| format!("project instructions failed: {:?}", failure.reason))?;
            let files = owner
                .declaration()
                .instructions
                .iter()
                .map(|file| tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    file_path: file.reference_path.clone(),
                    display_path: Some(file.display_path.clone()),
                    content: file.content.clone(),
                })
                .collect();
            return Ok((None, files));
        }
        let owner = crate::scan_project_catalog(target, cwd, home.as_deref())
            .map_err(|failure| format!("project discovery failed: {:?}", failure.reason))?;
        let mut notices = Vec::new();
        crate::push_skill_diagnostic_requests(&mut notices, owner.diagnostics().to_vec());
        for notice in notices {
            let _ = self.tx.send(notice);
        }
        Ok((Some(owner), Vec::new()))
    }

    fn publish_session_catalog(
        &mut self,
        session_id: tau_proto::SessionId,
    ) -> tau_client::ClientResult<()> {
        if !self.catalog_support && self.discovery_policy.reads_environment() {
            self.tx
                .send_checked(HarnessInputMessage::ExtensionNoticeRequest(
                    tau_proto::ExtensionNoticeRequest {
                        message: "project skills require a protocol 29.1 harness".into(),
                        level: tau_proto::NoticeLevel::Warning,
                    },
                ))?;
        }
        let target = CatalogTarget::Session {
            session_id: session_id.clone(),
        };
        let (scan, agents_files) = self
            .scan_catalog(target, std::env::current_dir().ok().as_deref())
            .unwrap_or_else(|message| {
                let _ = self.tx.send(HarnessInputMessage::ExtensionNoticeRequest(
                    tau_proto::ExtensionNoticeRequest {
                        message,
                        level: tau_proto::NoticeLevel::Warning,
                    },
                ));
                (None, vec![])
            });
        let catalog = scan
            .as_ref()
            .map(|owner| Box::new(owner.declaration().clone()));
        if let Some(owner) = scan {
            self.staged_catalogs.insert(None, owner);
        }
        let snapshot = tau_proto::ExtensionSessionDiscoverySnapshotDeclared {
            catalog,
            session_id: session_id.clone(),
            frontmatter_diagnostics: vec![],
            skills: vec![],
            agents_files,
        };
        crate::dispatch_session_discovery_messages(
            session_id,
            vec![HarnessInputMessage::emit_transient(
                Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot),
            )],
            &self.tx,
        )
    }

    /// Scan on the shell execution host without visiting user input roots.
    fn publish_current_discovery(
        &mut self,
        session_id: tau_proto::SessionId,
        agent_id: tau_proto::AgentId,
        initialization_id: tau_proto::AgentInitializationId,
        cwd: Result<PathBuf, String>,
        refresh_id: Option<u64>,
        include_binding: bool,
    ) -> tau_client::ClientResult<()> {
        let target = CatalogTarget::Agent {
            session_id: session_id.clone(),
            agent_id: agent_id.clone(),
            agent_initialization_id: initialization_id.clone(),
            workdir_key: Some(self.cwd_state.key()),
            refresh_id,
        };
        let scan = cwd.and_then(|cwd| self.scan_catalog(target, Some(&cwd)));
        let discovery_error = scan.as_ref().err().cloned();
        let (catalog, agents_files) = match scan {
            Ok((owner, files)) => {
                let declaration = owner
                    .as_ref()
                    .map(|owner| Box::new(owner.declaration().clone()));
                if let Some(owner) = owner {
                    self.staged_catalogs.insert(Some(agent_id.clone()), owner);
                }
                (declaration, files)
            }
            Err(_) => {
                self.staged_catalogs.remove(&Some(agent_id.clone()));
                if !include_binding || refresh_id.is_none() {
                    self.discovery_sources.insert(agent_id.clone(), None);
                }
                (None, vec![])
            }
        };
        let binding = include_binding.then(|| tau_proto::DiscoveryWorkdirBinding {
            metadata_key: self.cwd_state.key(),
            user_skills: vec![],
            user_candidates: vec![],
            retained_user_state: vec![],
            user_agents_files: vec![],
        });
        self.tx.send_checked(HarnessInputMessage::emit_transient(
            Event::ExtensionAgentDiscoverySnapshotDeclared(
                tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
                    catalog,
                    workdir_binding: binding,
                    refresh_id,
                    discovery_error,
                    frontmatter_diagnostics: vec![],
                    session_id,
                    agent_id,
                    agent_initialization_id: initialization_id,
                    skills: vec![],
                    agents_files,
                },
            ),
        ))
    }

    /// Reply only to this loaded source's canonical committed-value request.
    fn handle_discovery_refresh(
        &mut self,
        request: tau_proto::HarnessAgentDiscoveryRefreshRequested,
    ) -> tau_client::ClientResult<()> {
        if request.metadata_key != self.cwd_state.key()
            || self.cwd_state.initialization(&request.agent_id)
                != Some((
                    request.session_id.clone(),
                    request.agent_initialization_id.clone(),
                ))
        {
            return Ok(());
        }
        if self
            .latest_scan
            .get(&request.agent_id)
            .is_some_and(|old| *old >= request.refresh_id)
        {
            return Ok(());
        }
        self.latest_scan
            .insert(request.agent_id.clone(), request.refresh_id);
        let cwd = match request.metadata_value {
            Some(CborValue::Text(path)) => Ok(PathBuf::from(path)),
            _ => Err("committed cwd is absent or malformed; retained user context only".to_owned()),
        };
        self.publish_current_discovery(
            request.session_id,
            request.agent_id,
            request.agent_initialization_id,
            cwd,
            Some(request.refresh_id),
            request.full_refresh,
        )
    }

    /// Release a setter only after its matching replacement was installed.
    fn handle_discovery_installed(
        &self,
        context: tau_proto::HarnessAgentContextInitialized,
    ) -> tau_client::ClientResult<()> {
        if self.cwd_state.initialization(&context.agent_id)
            != Some((context.session_id, context.agent_initialization_id))
        {
            return Ok(());
        }
        for refresh in context.discovery_refreshes {
            if refresh.metadata_key != self.cwd_state.key() {
                continue;
            }
            let Some((pending, committed_cwd)) = self
                .cwd_state
                .installed_pending_workdir_result(&context.agent_id, refresh.mutation_id.as_ref())
            else {
                continue;
            };
            if let Some(error) = refresh.error {
                self.send_pending_workdir_error(
                    pending,
                    &format!("cwd metadata committed, but discovery failed: {error}"),
                )?;
            } else if let Some(cwd) = committed_cwd {
                self.complete_pending_workdir_after_text_metadata(Some(pending), &cwd)?;
            } else {
                self.send_pending_workdir_error(
                    pending,
                    "cwd metadata committed, but the matching committed path is unavailable",
                )?;
            }
        }
        Ok(())
    }

    fn shutdown_session(&mut self) {
        self.shutdown();
        self.start_agent_owners.clear();
        self.discovery_sources.clear();
    }

    /// Retire admissions before sweeping: a worker missed by the sweep
    /// must already see retirement when it registers its waiter.
    fn retire_locks(&self, agent_id: &tau_proto::AgentId, reason: AgentRetirement) -> Vec<PathBuf> {
        self.cancellation.lifecycles.remove_agent(agent_id, reason);
        #[cfg(test)]
        self.cancellation.lifecycles.test_before_lock_sweep();
        self.lock_manager.release_agent(agent_id)
    }

    fn handle_start_agent_result(&mut self, result: tau_proto::StartAgentResult) {
        if let Some(agent_id) = self.start_agent_owners.remove(&result.query_id) {
            #[cfg(unix)]
            self.cancellation.sockets.retire(&agent_id);
            let parked = self.orders.retire(&agent_id);
            let released = self.retire_locks(&agent_id, AgentRetirement::DelegateReturned);
            for start in parked {
                start.report_cancelled(&self.tx);
            }
            if !released.is_empty()
                && let Some(session) = &self.bound_session_id
            {
                self.lock_receipts.lost(
                    &self.tx,
                    &self.interaction_target.instance,
                    session,
                    &agent_id,
                    released,
                );
            }
            if let Some(scheduler) = &self.scheduler {
                scheduler.cancel_agent(&agent_id);
            }
        }
    }

    fn handle_tool_cancel_request(&mut self, request: tau_proto::ToolCancelRequest) {
        if self.orders.cancel(&request.target_call_id, &self.tx) {
            return;
        }
        if self
            .cwd_state
            .request_pending_workdir_cancel(&request.target_call_id)
        {
            debug!(call_id = %request.target_call_id, "workdir cancellation deferred to metadata commit");
            return;
        }
        let Some(outcome) = self.cancellation.lifecycles.cancel(&request.target_call_id) else {
            debug!(call_id = %request.target_call_id, "tool cancellation requested for unknown call");
            return;
        };
        if outcome == CancelOutcome::PreventedEffect {
            if let Some(scheduler) = &self.scheduler {
                scheduler.cancel_queued_call(&request.target_call_id);
            }
            self.lock_manager
                .cancel_waiting_call(&request.target_call_id);
            debug!(call_id = %request.target_call_id, "tool cancellation prevented effect start");
            return;
        }
        self.blob_transfers
            .cancel(&request.target_call_id, &self.tx);
        let cancel_tx = self
            .cancellation
            .running_calls
            .lock()
            .expect("running call registry lock poisoned")
            .get(&request.target_call_id)
            .cloned();
        if let Some(cancel_tx) = cancel_tx {
            debug!(call_id = %request.target_call_id, "tool cancellation requested for running call");
            if cancel_tx.send(()).is_err() {
                debug!(call_id = %request.target_call_id, "shell cancellation receiver already gone");
            }
        } else {
            if self
                .lock_manager
                .cancel_waiting_call(&request.target_call_id)
            {
                debug!(call_id = %request.target_call_id, "cancellation requested for active dir-lock waiter");
            } else {
                debug!(call_id = %request.target_call_id, "active cancellation recorded before sender registration");
            }
        }
    }

    /// Drains blob filesystem completions.
    pub(super) fn drain_blob_commands(&mut self) -> tau_client::ClientResult<()> {
        let scheduler = self
            .scheduler
            .as_ref()
            .ok_or_else(|| tau_client::ClientError::handler("shell scheduler is shut down"))?;
        self.blob_transfers.drain(scheduler, &self.tx);
        Ok(())
    }

    /// Reissue due transfers after processing queued cancellation requests.
    pub(super) fn retry_due_blobs(&mut self) -> bool {
        let now = Instant::now();
        if self
            .blob_transfers
            .retry_deadline()
            .is_some_and(|at| at <= now)
        {
            self.blob_transfers.retry_due(now, &self.tx);
            return true;
        }
        false
    }

    /// Returns the earliest pending deadline that needs to wake the shell loop.
    pub(super) fn wake_deadline(&self) -> Option<Instant> {
        self.lock_receipts
            .deadline()
            .into_iter()
            .chain(self.blob_transfers.retry_deadline())
            .min()
    }

    /// Routes one exact-correlated Blob response to its typed transfer.
    pub(super) fn handle_blob_result(
        &mut self,
        result: tau_proto::BlobResult,
    ) -> tau_client::ClientResult<()> {
        #[cfg(unix)]
        let Some(result) = self.blob_projection.route(result) else {
            return Ok(());
        };
        let scheduler = self
            .scheduler
            .as_ref()
            .ok_or_else(|| tau_client::ClientError::handler("shell scheduler is shut down"))?;
        self.blob_transfers
            .handle_result(result, scheduler, &self.tx);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn handle_ui_shell_command(
        &self,
        cmd: tau_proto::UiShellCommand,
    ) -> tau_client::ClientResult<()> {
        self.handle_scoped_ui_shell_command(cmd, &self.tx, Arc::default())
    }

    fn handle_scoped_ui_shell_command(
        &self,
        cmd: tau_proto::UiShellCommand,
        tx: &Output,
        cancelled: Arc<AtomicBool>,
    ) -> tau_client::ClientResult<()> {
        if cmd
            .target_agent_id
            .as_ref()
            .is_some_and(|agent_id| self.cwd_state.pending_ready(agent_id).is_some())
        {
            send_ui_shell_saturated_failure(
                cmd,
                "workdir replay is not complete for the target agent".to_owned(),
                tx,
            );
            return Ok(());
        }
        let cwd = match cmd.target_agent_id.as_ref() {
            Some(agent_id) => self.cwd_state.get_or_default(agent_id),
            None => self.cwd_state.process_default(),
        };
        let cwd = match cwd {
            Ok(cwd) => cwd,
            Err(message) => {
                send_ui_shell_saturated_failure(cmd, message, tx);
                return Ok(());
            }
        };
        if let Err(error) = schedule_ui_shell_command(
            cmd,
            UiShellScheduleContext {
                cancelled,
                scheduler: self.scheduler()?,
                tx,
                shell_config: self.config.shell.clone(),
                running_ui_commands: Arc::clone(&self.running_ui_commands),
                shutdown_generation_counter: Arc::clone(&self.shutdown_generation_counter),
                scheduled_generation: self.shutdown_generation_counter.current(),
                cwd,
            },
        ) {
            let (cmd, message) = *error;
            send_ui_shell_saturated_failure(cmd, message, tx);
        }
        Ok(())
    }
}
