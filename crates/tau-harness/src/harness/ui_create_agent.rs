//! UI agent-creation admission and initial-prompt lifecycle.

use std::collections::HashSet;

use tau_proto::{AgentId, AgentPromptQueued, Event, HarnessOutputMessage};

use super::ui_interaction::UiInteractionAdmission;
use super::{Harness, user_skill_invocation};
use crate::agent::{InitialPromptCorrelation, PendingPrompt};
use crate::debug_log::DebugEventSensitivity;
use crate::error::HarnessError;
use crate::harness::subagents_tool::BOOTSTRAP_PROMPT_AGENT_METADATA_KEY;

const CREATE_AGENT_DIAGNOSTIC_MAX_CHARS: usize = 512;

/// Reserved per-generation admission facts for bootstrap on an existing main.
pub(super) const BOOTSTRAP_ADMISSION_PREFIX: &str = "tau.bootstrap_prompt.";

/// Bootstrap input waiting for the canonical candidate's membership
/// publication.
pub(super) struct PendingMainBootstrap {
    /// Authenticated private bootstrap client.
    pub(super) client_id: tau_proto::ConnectionId,
    /// Validated literal input and its response correlation.
    pub(super) request: tau_proto::UiCreateAgent,
    /// Durable restart-suppression generation.
    pub(super) bootstrap_id: String,
}

/// Admission data resolved before a create request mutates agent state.
struct ValidatedCreateAdmission {
    /// Loaded runtime parent, when the request names one.
    parent_cid: Option<AgentId>,
    /// One validated concrete context choice, not a role-preview
    /// representative.
    context: crate::agent::PreparedAgentContext,
}

/// Initial-prompt data retained after target creation or bootstrap resolution.
pub(super) struct CreatedInitialPrompt {
    /// Create request correlation returned to the requester.
    pub(super) request_id: String,
    /// Session that owns the created agent.
    pub(super) session_id: tau_proto::SessionId,
    /// Durable target identity returned by successful admission.
    pub(super) agent_id: tau_proto::AgentId,
    /// Exact initial-prompt correlation.
    ctx_id: String,
    /// Trusted user-requested decoding hint, not persisted as metadata.
    response_schema: Option<Box<serde_json::Value>>,
    /// Initial prompt text.
    text: String,
    /// User/internal classification for the prompt.
    message_class: tau_proto::PromptMessageClass,
    /// Authenticated originator projection for the prompt.
    originator: tau_proto::PromptOriginator,
    /// Whether skill expansion waits until dispatch.
    defer_skill_expansion: bool,
    /// Whether this exact prompt came from private serve bootstrap.
    pub(super) bootstrap_prompt: bool,
    /// Completed-response count when this input selected its target.
    user_response_baseline: u64,
}

impl Harness {
    /// Select canonical main's actual role, rejecting a conflicting startup
    /// role. An already-admitted generation is checked before this policy
    /// on restart.
    pub(crate) fn bootstrap_role(&self) -> Result<String, HarnessError> {
        let main_role = self
            .main_agent_id()
            .and_then(|id| {
                self.session_runtime
                    .agent_store
                    .loaded_agent_creation_record(id)
                    .and_then(|record| match &record.event {
                        Event::AgentStarted(started) => Some(started.role.as_str()),
                        _ => None,
                    })
            })
            .or_else(|| self.config.accepted_harness_settings.main_role());
        if let Some(role) = main_role {
            if self
                .config
                .accepted_harness_settings
                .startup_role
                .as_deref()
                .is_some_and(|requested| requested != role)
            {
                return Err(HarnessError::Participant(format!(
                    "bootstrap startup role conflicts with canonical main role `{role}`"
                )));
            }
            return Ok(role.to_owned());
        }
        Ok(self.config.selected_role.clone())
    }

    /// Find legacy creation markers and canonical-main admission facts.
    pub(crate) fn bootstrap_agent_for_id(
        &self,
        bootstrap_id: &str,
    ) -> Result<Option<tau_proto::AgentId>, HarnessError> {
        let registry = &self.agent_runtime.agent_registry;
        if !registry.roster_valid {
            return Err(HarnessError::Participant(
                "cannot verify bootstrap markers: session roster is unavailable".to_owned(),
            ));
        }
        let key =
            tau_proto::AgentMetadataKey::new(format!("{BOOTSTRAP_ADMISSION_PREFIX}{bootstrap_id}"));
        let mut found = None;
        // Partial restore can omit committed members from session_loaded;
        // pending membership publication can leave live agents out of the
        // roster.
        let store = &self.session_runtime.agent_store;
        for agent_id in registry.roster_loaded.union(&registry.session_loaded) {
            let missing = || {
                HarnessError::Participant(format!(
                    "cannot verify bootstrap markers for loaded agent `{agent_id}`: check its agent journal"
                ))
            };
            let tree = store.agent(agent_id.as_str()).ok_or_else(missing)?;
            let first = store
                .loaded_agent_creation_record(agent_id)
                .ok_or_else(missing)?;
            let Event::AgentStarted(started) = &first.event else {
                return Err(missing());
            };
            if first.seq.get() != 0 || &started.agent_id != agent_id {
                return Err(missing());
            }
            let admission = tree.metadata().get(&key);
            if admission.is_some_and(|entry| {
                entry.value != tau_proto::CborValue::Bool(true) || entry.inheritable
            }) {
                return Err(HarnessError::Participant(
                    "durable bootstrap admission marker is invalid".to_owned(),
                ));
            }
            let admitted = admission.is_some();
            let mut marker = None;
            for metadata in &started.metadata {
                if metadata.key.as_str() != BOOTSTRAP_PROMPT_AGENT_METADATA_KEY {
                    continue;
                }
                if marker.is_some() {
                    return Err(HarnessError::Participant(
                        "durable agent has multiple bootstrap markers".to_owned(),
                    ));
                }
                if metadata.inheritable {
                    return Err(HarnessError::Participant(
                        "durable bootstrap marker has invalid inheritance".to_owned(),
                    ));
                }
                let tau_proto::CborValue::Text(value) = &metadata.value else {
                    return Err(HarnessError::Participant(
                        "durable bootstrap marker has invalid value".to_owned(),
                    ));
                };
                value.parse::<crate::daemon::BootstrapId>().map_err(|_| {
                    HarnessError::Participant(
                        "durable bootstrap marker has invalid identifier".to_owned(),
                    )
                })?;
                marker = Some(value.as_str());
            }
            if (admitted || marker == Some(bootstrap_id))
                && found.replace(started.agent_id.clone()).is_some()
            {
                return Err(HarnessError::Participant(
                    "multiple durable agents claim the bootstrap id".to_owned(),
                ));
            }
        }
        Ok(found)
    }

    /// Reserve one request id for harness-owned bootstrap marker injection.
    pub(crate) fn register_bootstrap_create(&mut self, request_id: String, bootstrap_id: String) {
        self.ui_runtime
            .pending_bootstrap_creates
            .insert(request_id, bootstrap_id);
    }

    /// Repeat startup checks after the private client has read the source.
    fn recheck_bootstrap_create(
        &self,
        id: &str,
        targets_main: bool,
        req: &tau_proto::UiCreateAgent,
    ) -> Result<Option<AgentId>, HarnessError> {
        if let Some(agent_id) = self.bootstrap_agent_for_id(id)? {
            return Ok(Some(agent_id));
        }
        if !targets_main {
            return Ok(None);
        }
        if req.initial_prompt.is_none() {
            return Err(HarnessError::Participant(
                "private bootstrap request requires an initial prompt".to_owned(),
            ));
        }
        if req.role != self.bootstrap_role()? {
            return Err(HarnessError::Participant(
                "bootstrap request role conflicts with canonical main".to_owned(),
            ));
        }
        Ok(None)
    }

    /// Validate and execute one attached-UI create-agent request.
    pub(crate) fn handle_ui_create_agent_from(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        req: tau_proto::UiCreateAgent,
    ) -> Result<bool, HarnessError> {
        let request_id = req.request_id.clone();
        let session_id = req.session_id.clone();
        let bootstrap_id = self
            .ui_runtime
            .pending_bootstrap_creates
            .remove(&request_id);
        let Ok(ValidatedCreateAdmission {
            parent_cid,
            context,
        }) = self.validate_ui_create_agent_admission(client_id, &req)
        else {
            return Ok(true);
        };
        let targets_main = bootstrap_id.is_some()
            && (self.main_agent_id().is_some()
                || self.config.accepted_harness_settings.main_role().is_some());
        if let Some(id) = bootstrap_id.as_deref() {
            match self.recheck_bootstrap_create(id, targets_main, &req) {
                Ok(Some(agent_id)) => {
                    self.send_ui_create_agent_created(
                        client_id,
                        request_id,
                        session_id,
                        agent_id,
                        tau_proto::UiCreateAgentInitialPrompt::Queued,
                    );
                    return Ok(true);
                }
                Err(error) => {
                    self.send_ui_create_agent_rejection(
                        client_id,
                        request_id,
                        session_id,
                        tau_proto::UiCreateAgentRejection::CreationFailed,
                        error.to_string(),
                        None,
                    );
                    return Ok(true);
                }
                Ok(None) => {}
            }
        }
        if targets_main {
            // Install the owner before ensure: membership may publish inline.
            self.ui_runtime.pending_main_bootstrap = Some(PendingMainBootstrap {
                client_id: client_id.clone(),
                request: req,
                bootstrap_id: bootstrap_id.expect("registered bootstrap"),
            });
            if let Err(error) = self.ensure_main_agent() {
                if let Some(pending) = self.ui_runtime.pending_main_bootstrap.take() {
                    self.send_ui_create_agent_rejection(
                        &pending.client_id,
                        pending.request.request_id,
                        pending.request.session_id,
                        tau_proto::UiCreateAgentRejection::CreationFailed,
                        error,
                        None,
                    );
                }
            } else {
                self.fulfill_main_bootstrap();
            }
            return Ok(true);
        }
        let is_user_initial_prompt = req.initial_prompt.is_some()
            && req.originator.is_user()
            && !req.message_class.is_internal();
        let defer_initial_skill_expansion = is_user_initial_prompt
            && !req.literal
            && req.initial_prompt.as_deref().is_some_and(|text| {
                user_skill_invocation::parse_user_skill_command(text).is_some()
            });
        let initial_prompt = req.initial_prompt;
        let prompt_ctx_id = req.ctx_id.clone();
        let parent_ephemeral = parent_cid
            .as_ref()
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
            .is_some_and(|agent| agent.identity.persistence.is_ephemeral());
        let persistence = if req.ephemeral || parent_ephemeral {
            tau_core::AgentPersistenceMode::Ephemeral
        } else {
            tau_core::AgentPersistenceMode::Durable
        };
        let mut metadata = req.metadata;
        if let Some(bootstrap_id) = bootstrap_id.as_ref() {
            metadata.push(tau_proto::AgentInitialMetadata {
                key: tau_proto::AgentMetadataKey::new(BOOTSTRAP_PROMPT_AGENT_METADATA_KEY),
                value: tau_proto::CborValue::Text(bootstrap_id.clone()),
                inheritable: false,
            });
        }
        let cid = match self.try_create_user_agent_with_parent(
            req.session_id.clone(),
            &req.role,
            parent_cid,
            metadata,
            persistence,
            context,
        ) {
            Ok(cid) => cid,
            Err(error) => {
                self.emit_harness_failure(&format!("failed to create UI agent: {error}"));
                self.send_ui_create_agent_rejection(
                    client_id,
                    request_id,
                    session_id,
                    tau_proto::UiCreateAgentRejection::CreationFailed,
                    "failed to create agent".to_owned(),
                    None,
                );
                return Ok(true);
            }
        };
        let created_agent_id = self
            .target_agent_id_for_agent(&cid)
            .expect("new UI agent has a durable id");
        let bootstrap_prompt = bootstrap_id.is_some();
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(&cid) {
            if initial_prompt.is_none() {
                conv.dispatch.next_prompt =
                    prompt_ctx_id
                        .clone()
                        .map(|ctx_id| crate::agent::PromptCorrelation {
                            ctx_id,
                            response_schema: None,
                        });
            }
            conv.identity.model_override = req.model_override;
            conv.identity.effort_override = req.effort_override;
        }
        if let Some(text) = initial_prompt {
            let admission = CreatedInitialPrompt {
                request_id,
                session_id,
                agent_id: created_agent_id,
                response_schema: if is_user_initial_prompt {
                    req.response_schema
                } else {
                    None
                },
                ctx_id: prompt_ctx_id.expect("validated initial prompt correlation id"),
                text,
                message_class: req.message_class,
                originator: req.originator,
                defer_skill_expansion: defer_initial_skill_expansion,
                bootstrap_prompt,
                user_response_baseline: 0,
            };
            if is_user_initial_prompt {
                self.enqueue_ui_interaction(
                    client_id,
                    cid,
                    admission.agent_id.clone(),
                    UiInteractionAdmission::Created(admission),
                );
            } else {
                self.admit_created_initial_prompt(client_id, &cid, admission);
            }
        } else {
            self.send_ui_create_agent_created(
                client_id,
                request_id,
                session_id,
                created_agent_id,
                tau_proto::UiCreateAgentInitialPrompt::Absent,
            );
        }
        Ok(true)
    }

    /// Advance bootstrap only after canonical membership, including delayed
    /// loads.
    pub(super) fn fulfill_main_bootstrap(&mut self) {
        let Some(agent_id) = self.main_agent_id().cloned() else {
            return;
        };
        let Some(cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(&agent_id)
            .cloned()
        else {
            return;
        };
        let Some(pending) = self.ui_runtime.pending_main_bootstrap.take() else {
            return;
        };
        let req = pending.request;
        let baseline = self.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .visible_response_generation;
        let admission = CreatedInitialPrompt {
            request_id: req.request_id,
            session_id: req.session_id,
            agent_id: agent_id.clone(),
            response_schema: None,
            ctx_id: req.ctx_id.expect("validated bootstrap correlation"),
            text: req.initial_prompt.expect("bootstrap initial prompt"),
            message_class: req.message_class,
            originator: req.originator,
            defer_skill_expansion: false,
            bootstrap_prompt: true,
            user_response_baseline: baseline,
        };
        self.enqueue_ui_interaction(
            &pending.client_id,
            cid,
            agent_id,
            UiInteractionAdmission::Bootstrap {
                bootstrap_id: pending.bootstrap_id,
                admission,
            },
        );
    }

    /// Admit and dispatch the initial prompt after its agent commits.
    pub(super) fn admit_created_initial_prompt(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        cid: &AgentId,
        admission: CreatedInitialPrompt,
    ) {
        let CreatedInitialPrompt {
            request_id,
            session_id,
            agent_id,
            ctx_id,
            response_schema,
            text,
            message_class,
            originator,
            defer_skill_expansion,
            bootstrap_prompt,
            user_response_baseline,
        } = admission;
        let mut prompt = if message_class.is_internal() {
            PendingPrompt::untrusted_internal(text)
        } else if originator.is_user() {
            PendingPrompt::human_ui(text)
        } else {
            PendingPrompt::user(text)
        }
        .with_ctx_id(Some(ctx_id.clone()));
        // Preserve the response baseline captured when this input chose its
        // target; bootstrap can now address an already-active main.
        if prompt.submission_source == tau_proto::PromptSubmissionSource::HumanUi
            && !prompt.is_internal()
        {
            prompt.user_response_baseline = Some(user_response_baseline);
        }
        prompt.expand_user_skill_on_dispatch = defer_skill_expansion;
        prompt.initial_prompt_correlation = Some(InitialPromptCorrelation {
            response_schema,
            request_id: request_id.clone(),
            agent_id: agent_id.clone(),
            ctx_id: ctx_id.clone(),
            bootstrap_prompt,
            activation_through: None,
        });
        self.ensure_prompt_activation_observed(cid, &mut prompt);
        self.send_ui_create_agent_created(
            client_id,
            request_id.clone(),
            session_id.clone(),
            agent_id.clone(),
            tau_proto::UiCreateAgentInitialPrompt::Queued,
        );
        if prompt.expand_user_skill_on_dispatch
            || self.dispatch_blocked_for(cid)
            || !self.session_initialized(&session_id)
        {
            if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                conv.dispatch.pending_prompts.push_back(prompt.clone());
            }
            self.publish_event_with_debug_sensitivity(
                None,
                Event::AgentPromptQueued(AgentPromptQueued {
                    agent_id: agent_id.clone(),
                    retain_on_user_cancel: prompt.is_output_length_continuation(),
                    text: prompt.text,
                    message_class: prompt.message_class,
                }),
                if bootstrap_prompt {
                    DebugEventSensitivity::BootstrapPrompt
                } else {
                    DebugEventSensitivity::Ordinary
                },
            );
            self.try_advance_queue();
            return;
        }
        if let Err(message) = self.resolve_pending_user_skill_for_agent(cid, &mut prompt) {
            self.publish_initial_prompt_failed(
                InitialPromptCorrelation {
                    response_schema: None,
                    request_id,
                    agent_id,
                    ctx_id,
                    bootstrap_prompt,
                    activation_through: None,
                },
                tau_proto::AgentPromptFailureStage::Preprocessing,
                &bound_create_agent_diagnostic(message),
            );
            return;
        }
        if let Err(error) = self.dispatch_prompt_for_agent(cid, prompt) {
            self.emit_harness_failure(&format!(
                "failed to dispatch created UI agent's initial prompt: {error}"
            ));
            self.publish_initial_prompt_failed(
                InitialPromptCorrelation {
                    response_schema: None,
                    request_id,
                    agent_id,
                    ctx_id,
                    bootstrap_prompt,
                    activation_through: None,
                },
                tau_proto::AgentPromptFailureStage::Submission,
                "failed to submit initial prompt",
            );
        }
    }

    /// Validate immutable pre-creation fields and resolve the optional parent.
    fn validate_ui_create_agent_admission(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        req: &tau_proto::UiCreateAgent,
    ) -> Result<ValidatedCreateAdmission, ()> {
        let reject =
            |harness: &mut Self, reason: tau_proto::UiCreateAgentRejection, message: String| {
                harness.send_ui_create_agent_rejection(
                    client_id,
                    req.request_id.clone(),
                    req.session_id.clone(),
                    reason,
                    message,
                    None,
                );
                Err(())
            };
        if req.request_id.is_empty()
            || tau_proto::MAX_UI_CREATE_AGENT_REQUEST_ID_BYTES < req.request_id.len()
        {
            return reject(
                self,
                tau_proto::UiCreateAgentRejection::InvalidRequestId,
                "create-agent request id must contain 1 through 128 bytes".to_owned(),
            );
        }
        if req.initial_prompt.is_some()
            && !req.ctx_id.as_ref().is_some_and(|ctx_id| {
                !ctx_id.is_empty()
                    && ctx_id.len() <= tau_proto::MAX_UI_CREATE_AGENT_PROMPT_CTX_ID_BYTES
            })
        {
            return reject(
                self,
                tau_proto::UiCreateAgentRejection::InvalidRequestId,
                "initial prompt correlation id must contain 1 through 128 bytes".to_owned(),
            );
        }
        if req.session_id != self.session_runtime.current_session_id {
            let message = format!(
                "harness is bound to session `{}`; create-agent for `{}` rejected",
                self.session_runtime.current_session_id.as_str(),
                req.session_id.as_str()
            );
            return reject(
                self,
                tau_proto::UiCreateAgentRejection::StaleSession,
                message,
            );
        }
        if !self.config.available_roles.contains_key(&req.role) {
            let message = self
                .config
                .disabled_role_reasons
                .get(&req.role)
                .map(|reason| reason.message.clone())
                .unwrap_or_else(|| format!("unknown role `{}`", req.role));
            return reject(
                self,
                tau_proto::UiCreateAgentRejection::RoleUnavailable,
                message,
            );
        }
        let context = match self.prepare_new_agent_context(&req.role, req.model_override.as_ref()) {
            Ok(context) => context,
            Err(message) => {
                return reject(
                    self,
                    tau_proto::UiCreateAgentRejection::RoleUnavailable,
                    message,
                );
            }
        };
        if req
            .effort_override
            .is_some_and(|effort| !effort.is_nominal())
        {
            return reject(
                self,
                tau_proto::UiCreateAgentRejection::InvalidEffort,
                "create-agent effort must be provider_default, disabled, or between 0.0 and 1.0"
                    .to_owned(),
            );
        }
        if let Err(error) = self.validate_initial_agent_metadata(&req.metadata) {
            let message = format!("create-agent metadata rejected: {error}");
            return reject(
                self,
                tau_proto::UiCreateAgentRejection::InvalidMetadata,
                message,
            );
        }
        let parent_cid = if let Some(agent_id) = req.parent_agent.as_ref() {
            let Some(cid) = self
                .agent_runtime
                .agent_registry
                .agent_routes
                .get(agent_id.as_str())
                .cloned()
            else {
                let message =
                    format!("parent_agent `{agent_id}` is not loaded in the current session");
                return reject(
                    self,
                    tau_proto::UiCreateAgentRejection::ParentNotLoaded,
                    message,
                );
            };
            Some(cid)
        } else {
            None
        };
        Ok(ValidatedCreateAdmission {
            parent_cid,
            context,
        })
    }

    fn send_ui_create_agent_created(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        request_id: String,
        session_id: tau_proto::SessionId,
        agent_id: tau_proto::AgentId,
        initial_prompt: tau_proto::UiCreateAgentInitialPrompt,
    ) {
        let _ = self.runtime_io.bus.send_to(
            client_id,
            None,
            HarnessOutputMessage::deliver(Event::UiCreateAgentResult(
                tau_proto::UiCreateAgentResult {
                    request_id,
                    session_id,
                    outcome: tau_proto::UiCreateAgentOutcome::Created {
                        agent_id,
                        initial_prompt,
                    },
                },
            )),
        );
    }

    /// Publish one immutable pre-materialization prompt terminal.
    pub(super) fn publish_initial_prompt_failed(
        &mut self,
        correlation: InitialPromptCorrelation,
        stage: tau_proto::AgentPromptFailureStage,
        message: &str,
    ) {
        self.publish_initial_failure(correlation, stage, message, false);
    }

    /// A recalled cancellation still settles the creator, but only the
    /// separate recall event owns draft recovery and removal from the queue.
    pub(super) fn publish_initial_failure(
        &mut self,
        correlation: InitialPromptCorrelation,
        stage: tau_proto::AgentPromptFailureStage,
        message: &str,
        recalled: bool,
    ) {
        if let Some(cid) = self
            .agent_runtime
            .agent_registry
            .agent_routes
            .get(correlation.agent_id.as_str())
            .cloned()
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
            && agent
                .dispatch
                .next_prompt
                .as_ref()
                .is_some_and(|next| next.ctx_id == correlation.ctx_id)
        {
            agent.dispatch.next_prompt = None;
        }
        self.publish_event(
            None,
            Event::AgentPromptFailed(tau_proto::AgentPromptFailed {
                recalled,
                request_id: correlation.request_id,
                agent_id: correlation.agent_id,
                ctx_id: correlation.ctx_id,
                stage,
                message: bound_create_agent_diagnostic(message.to_owned()),
            }),
        );
    }

    /// Terminate every accepted initial prompt still owned by one agent.
    pub(super) fn fail_pending_initial_prompts(
        &mut self,
        cid: &AgentId,
        stage: tau_proto::AgentPromptFailureStage,
        message: &str,
    ) {
        let mut correlations = self
            .agent_runtime
            .agent_registry
            .agents
            .get_mut(cid)
            .map(|agent| {
                agent
                    .dispatch
                    .pending_prompts
                    .iter_mut()
                    .filter_map(|prompt| prompt.initial_prompt_correlation.take())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        correlations.extend(
            self.prompt_coordination
                .prompt_runtime
                .pending_initial_correlations
                .remove(cid),
        );
        for correlation in correlations {
            self.publish_initial_prompt_failed(correlation, stage, message);
        }
    }

    /// Terminate every accepted initial prompt still owned by the session.
    pub(super) fn fail_all_pending_initial_prompts(
        &mut self,
        stage: tau_proto::AgentPromptFailureStage,
        message: &str,
    ) {
        let mut agents = self
            .agent_runtime
            .agent_registry
            .agents
            .keys()
            .cloned()
            .collect::<HashSet<_>>();
        agents.extend(
            self.prompt_coordination
                .prompt_runtime
                .pending_initial_correlations
                .keys()
                .cloned(),
        );
        for cid in agents {
            self.fail_pending_initial_prompts(&cid, stage, message);
        }
    }

    /// Terminate one submitted initial prompt before provider materialization.
    pub(super) fn fail_initial_prompt_materialization(&mut self, cid: &AgentId, message: &str) {
        if let Some(correlation) = self
            .prompt_coordination
            .prompt_runtime
            .pending_initial_correlations
            .remove(cid)
        {
            self.retire_deferred_activation(cid, correlation.activation_through);
            self.publish_initial_prompt_failed(
                correlation,
                tau_proto::AgentPromptFailureStage::Submission,
                message,
            );
        }
    }

    /// Terminate an initial prompt whose render preflight failed before its
    /// activating submission entered durable history.
    pub(super) fn fail_initial_prompt_preflight(&mut self, correlation: InitialPromptCorrelation) {
        self.publish_initial_prompt_failed(
            correlation,
            tau_proto::AgentPromptFailureStage::Submission,
            "failed to validate initial prompt before submission",
        );
    }

    pub(super) fn send_ui_create_agent_rejection(
        &mut self,
        client_id: &tau_proto::ConnectionId,
        request_id: String,
        session_id: tau_proto::SessionId,
        reason: tau_proto::UiCreateAgentRejection,
        message: String,
        agent_id: Option<tau_proto::AgentId>,
    ) {
        let _ = self.runtime_io.bus.send_to(
            client_id,
            None,
            HarnessOutputMessage::deliver(Event::UiCreateAgentResult(
                tau_proto::UiCreateAgentResult {
                    request_id,
                    session_id,
                    outcome: tau_proto::UiCreateAgentOutcome::Rejected {
                        reason,
                        message: bound_create_agent_diagnostic(message),
                        agent_id,
                    },
                },
            )),
        );
    }
}

/// Bound a create-admission diagnostic before exposing it across the UI wire.
pub(super) fn bound_create_agent_diagnostic(message: String) -> String {
    let mut chars = message.chars();
    let mut bounded = chars
        .by_ref()
        .take(CREATE_AGENT_DIAGNOSTIC_MAX_CHARS)
        .collect::<String>();
    if chars.next().is_some() {
        bounded.push('…');
    }
    bounded
}
