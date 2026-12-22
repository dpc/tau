//! Optional session-owned identity and prompt-free lazy materialization.

use super::*;

impl Harness {
    /// Whether initial UI main demand leaves the implicit ordinary role unused.
    /// Explicit ordinary selection and headless startup keep their preflight.
    pub(super) fn startup_ordinary_role_is_unused(&self) -> bool {
        self.ui_runtime.initial_main_requested
            && self.config.accepted_harness_settings.startup_role.is_none()
            && self.config.accepted_harness_settings.main_role().is_some()
    }

    /// Approves exactly one immutable retained peer review. `true` means its
    /// worker receipt already exists; `false` means commit owns tool
    /// completion.
    pub(crate) fn release_peer_review(
        &mut self,
        conversation_id: &AgentId,
        source: tau_proto::PeerMessageReviewReference,
        call_id: ToolCallId,
        tool_name: ToolName,
        tool_type: tau_proto::ToolType,
    ) -> Result<bool, String> {
        let caller = self
            .ensure_agent_id_for_agent(conversation_id)
            .ok_or_else(|| "release caller is unavailable".to_owned())?;
        if self.main_agent_id() != Some(&caller)
            || source.main_agent_id != caller
            || !self.main_agent_is_eligible(&caller)
        {
            return Err(
                "only this session's available canonical main may release its reviews".to_owned(),
            );
        }
        let received = self
            .session_runtime
            .agent_store
            .agent(caller.as_str())
            .and_then(|tree| tree.peer_review_source(&source))
            .ok_or_else(|| "reference does not identify a retained peer review".to_owned())?;
        let recipient = &received.recipient_id;
        let already_delivered = self
            .session_runtime
            .agent_store
            .worker_peer_review_receipt(recipient, &source)
            .ok_or_else(|| {
                "reviewed worker history is unavailable; load the original worker before retrying"
                    .to_owned()
            })?;
        if already_delivered {
            return Ok(true);
        }
        if !self.review_continuation_is_live(&source) {
            self.decide_peer_review(
                conversation_id,
                source,
                tau_proto::PeerMessageReviewAction::Approve {
                    allow: tau_proto::PeerMessageReviewAllow::Message,
                    notice: None,
                },
                call_id,
                tool_name,
                tool_type,
            )?;
            return Ok(false);
        }
        if self.agent_message_recipient_status(recipient.as_str())
            != AgentMessageRecipientStatus::Live
        {
            return Err(
                "reviewed worker is unavailable; the original target cannot be replaced".to_owned(),
            );
        }
        if self.peer_messaging.pending_external_receive_acks.len()
            >= super::subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS
            || self
                .peer_messaging
                .pending_external_receive_acks
                .contains_key(&received.message_id)
        {
            return Err("peer receive or release is pending; retry later".to_owned());
        }
        let rate_admitted_at = self.admit_peer_input(
            recipient,
            super::subagents_tool::external_agent_message_admission_bytes(&received),
        )?;
        self.peer_messaging.pending_external_receive_acks.insert(
            received.message_id.clone(),
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(recipient.clone()),
                expected_receive: received.clone(),
                canceled: false,
                started: false,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::Release {
                    conversation_id: conversation_id.clone(),
                    call_id,
                    tool_name,
                    tool_type,
                },
            },
        );
        let received_at = self
            .session_runtime
            .agent_store
            .agent(caller.as_str())
            .and_then(|tree| tree.peer_review_entry(&source))
            .and_then(|entry| match entry {
                tau_core::AgentEntry::AgentMessage { received_at, .. } => *received_at,
                _ => None,
            });
        self.publish_agent_receive_with_receipt(received, received_at);
        Ok(false)
    }

    /// Revalidates main authority and every original fact immediately before
    /// publishing a linked worker receipt.
    pub(super) fn peer_release_is_valid(
        &self,
        conversation_id: &AgentId,
        received: &tau_proto::AgentMessageReceived,
    ) -> bool {
        let Some(tau_proto::PeerMessageReview::Released { source }) = &received.peer_review else {
            return false;
        };
        self.main_agent_id() == Some(&source.main_agent_id)
            && self.review_continuation_is_live(source)
            && self
                .session_runtime
                .agent_store
                .agent(source.main_agent_id.as_str())
                .is_some_and(|tree| {
                    matches!(
                        tree.peer_review_decision(source),
                        Some(tau_proto::PeerMessageReviewAction::Approve { .. })
                    )
                })
            && self.main_agent_is_eligible(&source.main_agent_id)
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(conversation_id)
                .and_then(|agent| agent.identity.agent_id.as_ref())
                == Some(&source.main_agent_id)
            && self
                .session_runtime
                .agent_store
                .agent(source.main_agent_id.as_str())
                .and_then(|tree| tree.peer_review_source(source))
                .as_ref()
                == Some(received)
            && self
                .session_runtime
                .agent_store
                .agent(received.recipient_id.as_str())
                .is_some_and(|tree| !tree.has_peer_review_receipt(source))
    }

    /// Drops failed runtime discovery without changing durable main membership.
    pub(super) fn retire_unavailable_main_context(&mut self, main: &AgentId) {
        self.prompt_coordination
            .context_discovery
            .retire_agent(main);
        self.agent_runtime
            .agent_registry
            .navigation_modes
            .remove(main);
    }

    /// Collect installed subscriptions released by synchronous resolution,
    /// including nested membership or discovery callbacks. The caller owns
    /// their replay: either ordinary Subscribe or the post-init history pass.
    pub(super) fn fulfill_ui_main_demands(&mut self) -> HashSet<tau_proto::ConnectionId> {
        if self.ui_runtime.main_demand_clients.is_empty()
            || self.ui_runtime.resolving_main.is_some()
            || !self.session_initialized(&self.session_runtime.current_session_id)
        {
            return HashSet::new();
        }
        self.ui_runtime.resolving_main = Some(HashSet::new());
        match self.ensure_main_agent() {
            Ok(Some(_)) if self.main_agent_id().is_none() => {}
            Ok(_) => self.release_ui_main_demands(None),
            Err(error) => self.fail_ui_main_demands(&error),
        }
        self.ui_runtime
            .resolving_main
            .take()
            .expect("synchronous resolution")
    }

    /// Continue only subscriptions held for canonical membership.
    pub(super) fn complete_ui_main_demands(&mut self) {
        self.fulfill_main_bootstrap();
        self.release_ui_main_demands(None);
    }

    /// Undo the provisional runtime before replay can snapshot it. Creation
    /// committed independently, but there is no membership to unload.
    pub(super) fn reject_main_candidate_load(
        &mut self,
        load: &tau_proto::SessionAgentLoaded,
        reason: &str,
    ) {
        let agent = &load.agent_id;
        if !load.main
            || load.session_id != self.session_runtime.current_session_id
            || self
                .session_runtime
                .current_session_state
                .main_candidate
                .as_ref()
                != Some(agent)
            || self.retained_main_agent_id().is_some()
            || self
                .prompt_coordination
                .context_discovery
                .pending_agents
                .get(agent)
                .is_none_or(|pending| pending.initialization_id != load.agent_initialization_id)
        {
            return;
        }

        self.session_runtime.current_session_state.main_candidate = None;
        let registry = &mut self.agent_runtime.agent_registry;
        registry.session_loaded.remove(agent);
        registry.session_ever_loaded.remove(agent);
        self.retire_unavailable_main_context(agent);
        // Live observers can already have seen AgentStarted. Discard the
        // initial navigation snapshot queued behind membership and retire
        // the visible runtime without asserting a membership change.
        self.runtime_io.publication.deferred.retain(|publish| {
            !matches!(publish.event(), Event::AgentStatsUpdated(stats) if &stats.agent_id == agent)
        });
        self.fail_agent_initialization(agent, reason);
        self.publish_event(
            None,
            Event::AgentRuntimeUnavailable(tau_proto::AgentRuntimeUnavailable {
                session_id: load.session_id.clone(),
                agent_id: agent.clone(),
            }),
        );
        self.fail_ui_main_demands(reason);
    }

    /// Failure of main selection does not imply failure of replay. Preserve
    /// the bootstrap rejection and notify each requester before catch-up.
    pub(super) fn fail_ui_main_demands(&mut self, error: &str) {
        if let Some(pending) = self.ui_runtime.pending_main_bootstrap.take() {
            self.send_ui_create_agent_rejection(
                &pending.client_id,
                pending.request.request_id,
                pending.request.session_id,
                tau_proto::UiCreateAgentRejection::CreationFailed,
                error.to_owned(),
                None,
            );
        }
        self.release_ui_main_demands(Some(error));
    }

    fn release_ui_main_demands(&mut self, error: Option<&str>) {
        // Restored membership can publish before startup catch-up. Keep
        // even live-only waiters until that pass can own their boundary.
        if !self.session_initialized(&self.session_runtime.current_session_id) {
            return;
        }
        let mut released = HashSet::new();
        for (client, held) in std::mem::take(&mut self.ui_runtime.main_demand_clients) {
            if let Some(error) = error {
                self.send_direct_harness_notice(
                    &client,
                    tau_proto::notice_kind::HARNESS_INTERNAL_WARNING,
                    tau_proto::NoticeLevel::Warning,
                    tau_proto::NoticePurpose::Alert,
                    error.to_owned(),
                );
            }
            if held {
                released.insert(client);
            }
        }
        if let Some(resolving) = &mut self.ui_runtime.resolving_main {
            resolving.extend(released);
        } else {
            self.resume_main_subscriptions(released);
        }
    }

    /// History can cool again while a membership publication is parked.
    pub(super) fn resume_main_subscriptions(&mut self, released: HashSet<tau_proto::ConnectionId>) {
        for client in released {
            let Some(historical) = self.runtime_io.bus.historical_subscriptions(&client) else {
                continue;
            };
            let historical = historical.to_vec();
            let live = self
                .runtime_io
                .bus
                .live_subscriptions(&client)
                .map(<[_]>::to_vec)
                .unwrap_or_default();
            let _ = self.complete_subscription(&client, historical, live);
        }
    }

    /// Returns the main binding visible to the current runtime.
    pub(crate) fn main_agent_id(&self) -> Option<&AgentId> {
        self.session_runtime
            .store
            .session(self.session_runtime.current_session_id.as_str())
            .and_then(tau_core::SessionMembership::main_agent_id)
    }

    /// Demand and replay must also respect a binding hidden by same-ID New.
    pub(super) fn retained_main_agent_id(&self) -> Option<&AgentId> {
        self.session_runtime
            .store
            .retained_main_agent_id(&self.session_runtime.current_session_id)
    }

    /// Recognizes the canonical main or the one serialized live load candidate.
    pub(super) fn is_main_agent_load(&self, agent_id: &AgentId) -> bool {
        self.main_agent_id() == Some(agent_id)
            || self
                .session_runtime
                .current_session_state
                .main_candidate
                .as_ref()
                == Some(agent_id)
    }

    /// Materializes the configured main without admitting a prompt or
    /// inference.
    ///
    /// Ordinary creation and membership are independent transitions. An unused
    /// candidate after a crash is harmless; retained membership alone binds
    /// main. A bound identity is never silently replaced when its runtime
    /// is absent.
    pub(crate) fn ensure_main_agent(&mut self) -> Result<Option<AgentId>, String> {
        if self.ui_runtime.shutdown_requested
            || self.session_runtime.shutdown_published
            || !self.agent_runtime.agent_registry.roster_valid
        {
            return Err(
                "session main is unavailable during shutdown or failed restoration".to_owned(),
            );
        }
        if let Some(main) = self.retained_main_agent_id().cloned().or_else(|| {
            self.session_runtime
                .current_session_state
                .main_candidate
                .clone()
        }) {
            return if self.is_main_agent_load(&main) && self.main_agent_is_eligible(&main) {
                Ok(Some(main))
            } else {
                Err(format!("session main agent `{main}` is unavailable"))
            };
        }
        let Some(role) = self.config.accepted_harness_settings.main_role() else {
            return Ok(None);
        };
        let query = tau_proto::StartAgentRequest {
            trusted_internal_spans: Vec::new(),
            query_id: "session-main".to_owned(),
            instruction: String::new(),
            role: Some(role.to_owned()),
            input_stats: Default::default(),
            tool_call_id: None,
            task_name: None,
            parent_agent: None,
        };
        let pending = self
            .prepare_start_agent_request(harness_connection_id(), query)?
            .ok_or_else(|| "configured session main role is unavailable".to_owned())?;
        let agent_id = crate::parse_agent_id(&pending.agent_id);
        self.session_runtime.current_session_state.main_candidate = Some(agent_id.clone());
        // Reuse the ordinary receiving lifecycle: no initial prompt, normal
        // tool surface, and resumability without a completed startup
        // model dispatch. Its creation marker does not confer
        // session-main authority.
        if let Err(error) = self.start_peer_agent_request(pending) {
            if self.main_agent_id().is_none() {
                self.session_runtime.current_session_state.main_candidate = None;
            }
            return Err(error.to_string());
        }
        Ok(Some(agent_id))
    }

    /// Checks current runtime and actual role availability without consulting
    /// today's main-role designation or substituting a different instance.
    pub(crate) fn main_agent_is_eligible(&self, agent_id: &AgentId) -> bool {
        if self.agent_message_recipient_status(agent_id.as_str())
            != AgentMessageRecipientStatus::Live
        {
            return false;
        }
        let agent = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(agent_id)
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid));
        agent.is_some_and(|agent| {
            let role = self.role_name_for_agent(agent);
            let model = self.model_for_agent_role(agent);
            self.config.available_roles.contains_key(&role)
                && model.is_some()
                && self
                    .validate_required_tools_for_role_model(&role, model.as_ref())
                    .is_ok()
        })
    }
}
