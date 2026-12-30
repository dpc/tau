//! Canonical workdir mutations and source-local discovery replacement.

use super::*;

/// A missing or disconnected scanner must not permanently block model recovery.
pub(super) const DISCOVERY_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const DISCOVERY_FRESHNESS: Duration = Duration::from_secs(600);

impl Harness {
    /// Follow the supervisor's configured-instance replacement mapping, never a
    /// peer-claimed key or name, while keeping retained discovery source-local.
    pub(super) fn rebind_workdir_discovery_source(
        &mut self,
        previous: &tau_proto::ConnectionId,
        replacement: &tau_proto::ConnectionId,
    ) {
        let state = &mut self.prompt_coordination.context_discovery;
        state.replacement_sources.remove(previous);
        state.replacement_sources.insert(replacement.clone());
        for pending in state.pending_agents.values_mut() {
            pending.rebind_source(previous, replacement);
        }
        for frozen in state.frozen_agents.values_mut() {
            frozen.rebind_source(previous, replacement);
        }
    }

    /// Only a configured replacement can rebind an already-frozen package.
    /// Its session declaration must not replace an agent-specific snapshot.
    pub(super) fn recover_packaged_guides(
        &mut self,
        owner: &tau_proto::ConnectionId,
        skills: &[(tau_proto::SkillName, DiscoveredSkill)],
        files: &[DiscoveredAgentsFile],
    ) {
        let state = &mut self.prompt_coordination.context_discovery;
        if !state.replacement_sources.remove(owner) {
            return;
        }
        let needs_rebind = |inputs: &AgentDiscovery| {
            !inputs.workdir_sources.contains_key(owner) && !inputs.agent_sources.contains(owner)
                && inputs.skill_candidates.values().flatten().any(|skill| &skill.source_id == owner &&
                    matches!(&skill.source, DiscoveredSkillSource::Catalog {address: Some(address), ..} if &address.owner != owner))
        };
        for (id, frozen) in &state.frozen_agents {
            if !state.pending_agents.contains_key(id) && needs_rebind(frozen) {
                let mut pending = frozen.clone();
                pending.waiting_on.clear();
                pending.superseded_refreshes.clear();
                for source in pending.workdir_sources.values_mut() {
                    source.refresh = None;
                }
                state.pending_agents.insert(id.clone(), pending);
            }
        }
        let mut updated = Vec::new();
        for (id, pending) in &mut state.pending_agents {
            if !needs_rebind(pending) {
                continue;
            }
            pending.retained_install = None;
            pending.revision = pending
                .revision
                .checked_add(1)
                .expect("discovery revision exhausted");
            replace_discovery_source(
                &mut pending.skill_candidates,
                &mut pending.skills,
                &mut pending.agents_files,
                owner,
                skills.to_vec(),
                files.to_vec(),
            );
            updated.push(id.clone());
        }
        for id in updated {
            if let Err(error) = self.finalize_agent_discovery(&id) {
                self.fail_agent_initialization(&id, &error.to_string());
            }
        }
    }

    /// Establish the readiness barrier at the actual canonical metadata commit.
    pub(super) fn begin_workdir_discovery_refresh(
        &mut self,
        agent_id: &tau_proto::AgentId,
        key: &tau_proto::AgentMetadataKey,
        value: Option<tau_proto::CborValue>,
        mutation_id: Option<tau_proto::AgentMetadataMutationId>,
    ) {
        self.request_discovery_scan(agent_id, key, value, mutation_id, false);
    }

    /// Join normal activity, never adding an activation or an idle timer.
    pub(super) fn refresh_discovery_if_due(&mut self, cid: &AgentId) -> bool {
        if self.discovery_checkpoint_is_protected(cid) {
            return false;
        }
        let Some(id) = self.target_agent_id_for_agent(cid) else {
            return false;
        };
        let state = &self.prompt_coordination.context_discovery;
        if state.pending_agents.contains_key(&id) {
            return false;
        }
        let Some(frozen) = state.frozen_agents.get(&id) else {
            return false;
        };
        let now = Instant::now();
        let keys = frozen
            .workdir_sources
            .values()
            .filter(|s| s.next_scan <= now)
            .map(|s| s.metadata_key.clone())
            .collect::<HashSet<_>>();
        let needs_user_update = frozen.user_generation != state.user.generation;
        let scanning = self.join_user_scan_if_due();
        if scanning || needs_user_update {
            self.prepare_user_checkpoint(&id, scanning || keys.is_empty());
        }
        for key in &keys {
            let value = self
                .session_runtime
                .agent_store
                .agent(&id)
                .and_then(|tree| tree.metadata().get(key))
                .map(|entry| entry.value.clone());
            self.request_discovery_scan(&id, key, value, None, true);
        }
        if keys.is_empty() && !scanning && needs_user_update {
            // Installation may resume a parked dispatch. Finish on a fresh loop
            // stack after this caller has registered its ordinary obligation.
            let _ = self
                .runtime_io
                .tx
                .send(HarnessEvent::Command(HarnessCommand::AdoptUserDiscovery));
        }
        scanning || needs_user_update || !keys.is_empty()
    }

    fn request_discovery_scan(
        &mut self,
        agent_id: &AgentId,
        key: &tau_proto::AgentMetadataKey,
        value: Option<tau_proto::CborValue>,
        mutation_id: Option<tau_proto::AgentMetadataMutationId>,
        full_refresh: bool,
    ) {
        let state = &mut self.prompt_coordination.context_discovery;
        if !state.pending_agents.contains_key(agent_id) {
            let Some(frozen) = state.frozen_agents.get(agent_id) else {
                return;
            };
            if !frozen
                .workdir_sources
                .values()
                .any(|source| &source.metadata_key == key)
            {
                return;
            }
            let mut pending = frozen.clone();
            pending.waiting_on.clear();
            pending.publishing_revision = None;
            pending.superseded_refreshes.clear();
            for source in pending.workdir_sources.values_mut() {
                source.refresh = None;
            }
            state.pending_agents.insert(agent_id.clone(), pending);
        }
        let pending = state
            .pending_agents
            .get_mut(agent_id)
            .expect("pending discovery exists");
        let sources = pending
            .workdir_sources
            .iter()
            .filter(|(_, source)| &source.metadata_key == key)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        if sources.is_empty() {
            // A loaded agent can receive metadata before the shell declares
            // which key it scanned. Keep only the latest value for each key.
            if !full_refresh && !state.frozen_agents.contains_key(agent_id) {
                let dirty = pending
                    .pre_binding_mutations
                    .entry(key.clone())
                    .or_default();
                if let Some(previous) = dirty.mutation_id.take() {
                    dirty.superseded.push(previous);
                }
                dirty.value = value;
                dirty.mutation_id = mutation_id;
            }
            return;
        }
        pending.retained_install = None;
        pending.revision = pending
            .revision
            .checked_add(1)
            .expect("discovery revision exhausted");
        let refresh_id = pending.revision;
        let initialization_id = pending.initialization_id.clone();
        let mut requests = Vec::new();
        for source_id in sources {
            let source = pending
                .workdir_sources
                .get_mut(&source_id)
                .expect("selected source");
            if let Some(mut superseded) = source.refresh.take()
                && superseded.mutation_id.is_some()
            {
                superseded.error =
                    Some("cwd changed again before discovery was installed".to_owned());
                pending.superseded_refreshes.push(superseded);
            }
            source.refresh = Some(tau_proto::DiscoveryRefreshOutcome {
                metadata_key: key.clone(),
                refresh_id,
                mutation_id: mutation_id.clone(),
                error: None,
            });
            source.deadline = Some(Instant::now() + DISCOVERY_REFRESH_TIMEOUT);
            source.full_refresh = full_refresh;
            // 29.0 decodes a private user snapshot for a narrow scan. Request
            // its ordinary full scan instead; discard its user rows and keep
            // the actual hard/soft disposition above on the harness.
            let wire_full = full_refresh
                || !tau_proto::skill_catalog::supported_by(
                    self.runtime_io.bus.protocol_version(&source_id),
                );
            requests.push(tau_proto::HarnessAgentDiscoveryRefreshRequested {
                full_refresh: wire_full,
                session_id: self.session_runtime.current_session_id.clone(),
                agent_id: agent_id.clone(),
                agent_initialization_id: initialization_id.clone(),
                metadata_key: key.clone(),
                metadata_value: value.clone(),
                refresh_id,
                retained_user_state: Vec::new(),
            });
        }
        for request in requests {
            self.publish_event(
                Some(harness_connection_id()),
                Event::HarnessAgentDiscoveryRefreshRequested(request),
            );
        }
    }

    /// Return the first source scan deadline without coupling it to tool
    /// lifetime.
    pub(super) fn next_discovery_refresh_deadline(&self) -> Option<Instant> {
        self.prompt_coordination
            .context_discovery
            .pending_agents
            .values()
            .flat_map(|pending| pending.workdir_sources.values())
            .filter_map(|source| source.deadline)
            .chain(
                self.prompt_coordination
                    .context_discovery
                    .skill_reads
                    .next_deadline(),
            )
            .chain(self.prompt_coordination.context_discovery.user.deadline)
            .min()
    }

    /// Install retained user inputs when a scan cannot complete.
    pub(super) fn fail_discovery_refresh(
        &mut self,
        agent_id: &tau_proto::AgentId,
        source_id: &tau_proto::ConnectionId,
        error: &str,
    ) {
        let Some(pending) = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get_mut(agent_id)
        else {
            return;
        };
        let Some(source) = pending.workdir_sources.get_mut(source_id) else {
            return;
        };
        if source.deadline.take().is_none() && !pending.waiting_on.contains(source_id) {
            return;
        }
        source.error = Some(error.to_owned());
        if let Some(refresh) = &mut source.refresh {
            refresh.error = Some(error.to_owned());
        }
        if source.full_refresh {
            source.next_scan = Instant::now() + DISCOVERY_REFRESH_TIMEOUT;
        } else {
            source.binding_valid = false;
            pending.catalog_ids.remove(source_id);
            replace_discovery_source(
                &mut pending.skill_candidates,
                &mut pending.skills,
                &mut pending.agents_files,
                source_id,
                Vec::new(),
                Vec::new(),
            );
        }
        if let Err(error) = self.finalize_agent_discovery(agent_id) {
            self.fail_agent_initialization(agent_id, &error.to_string());
        }
    }

    /// Convert expired scans into ordinary durable degraded replacements.
    pub(super) fn process_discovery_refresh_deadlines(&mut self, now: Instant) {
        self.expire_user_scan(now);
        self.expire_skill_reads(None, now);
        let expired = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .iter()
            .flat_map(|(agent, pending)| {
                pending
                    .workdir_sources
                    .iter()
                    .filter(|(_, source)| source.deadline.is_some_and(|deadline| deadline <= now))
                    .map(move |(source, _)| (agent.clone(), source.clone()))
            })
            .collect::<Vec<_>>();
        for (agent, source) in expired {
            self.fail_discovery_refresh(&agent, &source, "discovery scan timed out");
        }
    }

    /// Retain only definite nonacceptance; accepted or ambiguous persistence
    /// outcomes never authorize another append.
    pub(super) fn retain_capacity_rejected_discovery_install(&mut self, event: &Event) {
        let Event::AgentInitializationContextSet(context) = event else {
            return;
        };
        if let Some(pending) = self
            .prompt_coordination
            .context_discovery
            .pending_agents
            .get_mut(&context.agent_id)
            && pending.initialization_id == context.agent_initialization_id
            && pending.revision == context.discovery_revision
        {
            pending.retained_install = Some(context.clone());
        }
    }

    /// A newer canonical write may have overtaken a deferred install.
    pub(super) fn discovery_install_is_current(
        &self,
        context: &tau_proto::AgentInitializationContextSet,
    ) -> bool {
        context.session_id == self.session_runtime.current_session_id
            && self
                .prompt_coordination
                .context_discovery
                .pending_agents
                .get(&context.agent_id)
                .is_some_and(|pending| {
                    pending.initialization_id == context.agent_initialization_id
                        && pending.revision == context.discovery_revision
                        && pending.inputs_ready()
                })
    }

    /// Authorize one attempt per retained owner, even if publication is busy.
    pub(super) fn retry_capacity_rejected_discovery_installs(&mut self) {
        let state = &mut self.prompt_coordination.context_discovery;
        state.ready_installs = state
            .pending_agents
            .values()
            .filter_map(|pending| {
                let context = pending.retained_install.as_ref()?;
                Some((
                    context.agent_id.clone(),
                    context.agent_initialization_id.clone(),
                    context.discovery_revision,
                ))
            })
            .collect();
        self.drain_retry_ready_discovery_installs();
    }

    /// Retry only after older publications drain. A projection can park a
    /// new interceptor or reenter idle dispatch, so take one owner at a time.
    pub(super) fn drain_retry_ready_discovery_installs(&mut self) {
        let state = &mut self.prompt_coordination.context_discovery;
        if state.draining_installs || state.ready_installs.is_empty() {
            return;
        }
        state.draining_installs = true;
        while self.publish_chain_is_idle() {
            let state = &mut self.prompt_coordination.context_discovery;
            let Some((id, initialization_id, revision)) = state.ready_installs.pop() else {
                break;
            };
            let Some(pending) = state.pending_agents.get_mut(&id) else {
                continue;
            };
            if pending.initialization_id != initialization_id || pending.revision != revision {
                continue;
            }
            let Some(context) = pending.retained_install.take() else {
                continue;
            };
            if self
                .runtime_agent_id_for_target_agent(Some(id.as_str()))
                .is_none()
            {
                continue;
            }
            self.commit_event(
                None,
                &interception::PeerPublicationContext::default(),
                Event::AgentInitializationContextSet(context),
                true,
                None,
                interception::PublicationOutcomeOwners {
                    ui_interaction: None,
                    prompt_acceptance: None,
                    start: None,
                },
            );
        }
        self.prompt_coordination.context_discovery.draining_installs = false;
    }
}
