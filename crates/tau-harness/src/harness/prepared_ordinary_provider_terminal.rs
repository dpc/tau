//! Complete ordinary terminal shaping before accounting or lifecycle effects.

use super::*;

/// Deferred ordinary-terminal effects and classification accompanying the
/// already-enriched response. Preparation changes only caller-owned values.
pub(super) struct PreparedOrdinaryProviderTerminal {
    /// Whether the reconciled terminal owns tool dispatch.
    pub(super) requested_tool_calls: bool,
    /// Diagnostic owed for a tool-call stop with no actual calls.
    pub(super) missing_tool_calls: bool,
    /// Normalized declarations and their prompt-frozen execution policies.
    pub(super) normalized_tool_calls: NormalizedFinishedToolCalls,
    /// Continuation ownership and cursor to install at the old effect boundary.
    pub(super) output_length: prepared_output_length_continuation::PreparedOutputLengthContinuation,
    /// Validated controls withheld until this terminal commits.
    pub(super) trailers: Vec<response_trailer::ResponseTrailer>,
    /// Frozen non-tool query classification used by later reducers.
    pub(super) is_non_tool_ext_query: bool,
    /// Policy with all the controls authorized at response arrival.
    pub(super) policy: PreparedOrdinaryTerminalPolicy,
    /// Alternate canonical response and policy if main eligibility is revoked.
    pub(super) vetoed: Option<Box<PreparedTrailerVeto>>,
    /// Whether live main authority can still change the policy match.
    pub(super) status_revocable: bool,
    /// Trailer-free final policy if cancellation replaces a nonterminal
    /// candidate.
    pub(super) cancellation: Option<Box<gated_final::ProviderCancellation>>,
}

/// Terminal policy computed from a single view of the accepted controls.
pub(super) struct PreparedOrdinaryTerminalPolicy {
    /// Final-status gate decided against the prepared response.
    pub(super) final_status_plan: ProviderTerminalPlan,
    /// Prompt-frozen availability to install before outer-turn policy effects.
    pub(super) status_was_available: Option<bool>,
    /// Whether the final-status gate challenges this response.
    pub(super) final_status_challenged: bool,
    /// Whether the side conversation retains a pending-message wake.
    pub(super) continues_for_pending_message_wake: bool,
    /// Ordinary success classification used by watcher and turn reducers.
    pub(super) successful: bool,
    /// Exact eager decision and diagnostic, without cursor allocation.
    pub(super) automatic:
        prepared_automatic_compaction_decision::PreparedAutomaticCompactionDecision,
}

/// Ready-to-publish alternative where all main-only trailers remain prose.
pub(super) struct PreparedTrailerVeto {
    /// Alternate output and canonical policy fields before wire enrichment.
    pub(super) response: ProviderResponseFinished,
    /// Remaining prompt-authorized controls in canonical order.
    pub(super) trailers: Vec<response_trailer::ResponseTrailer>,
    /// Policy classification against just the remaining controls.
    pub(super) policy: PreparedOrdinaryTerminalPolicy,
}

/// Shared inputs for policy projections before and after a live veto.
struct OrdinaryPolicyInputs {
    /// Whether tool dispatch, rather than final status, owns the terminal.
    requested_tool_calls: bool,
    /// Whether an inline compaction boundary suppresses eager decisions.
    contains_compaction: bool,
    /// Whether the side conversation continues for a queued wake.
    continues_for_pending_message_wake: bool,
    /// Whether the terminal can apply controls.
    successful: bool,
    /// Cursor after output-length preparation but before eager preparation.
    next_prompt_index: Option<u64>,
    /// Reported usage for threshold evaluation.
    input_tokens: Option<u64>,
    /// Independent local CLI reply addresses to challenge.
    replies: Vec<String>,
}

impl Harness {
    /// Attach all remaining ordinary canonical fields before terminal effects.
    /// The response must already carry normalized accounting and telemetry.
    pub(super) fn prepare_ordinary_provider_terminal(
        &self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        projection: &mut terminal_response_projection::TerminalResponseProjection,
    ) -> PreparedOrdinaryProviderTerminal {
        self.normalize_response_continuation(cid, response, !projection.tool_calls.is_empty());
        let missing_tool_calls =
            response_requests_tool_calls(response) && projection.tool_calls.is_empty();
        let tool_calls_with_non_tool_stop =
            !response_requests_tool_calls(response) && !projection.tool_calls.is_empty();
        let mut requested_tool_calls = !projection.tool_calls.is_empty();
        // Length-stopped declarations are incomplete output, never executable.
        if response.stop_reason == ProviderStopReason::Length && requested_tool_calls {
            requested_tool_calls = false;
            projection.tool_calls.clear();
        }
        let operation = self
            .prompt_coordination
            .prompt_runtime
            .operations
            .get(&response.agent_prompt_id)
            .copied()
            .unwrap_or_default();
        let output_length = self.prepare_output_length_continuation(
            cid,
            response,
            operation.0,
            requested_tool_calls,
        );
        response.output_length_disposition = output_length.disposition.clone();
        let input_tokens = response
            .usage
            .as_ref()
            .map(|usage| usage.prompt_sent_tokens);
        if projection.contains_compaction {
            self.attach_finished_response_compaction_usage(response, input_tokens);
        }
        let is_non_tool_prompt_surface = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(Self::agent_uses_non_tool_prompt_surface);
        let is_non_tool_ext_query = self.is_non_tool_extension_query(cid);
        let declaration = requested_tool_calls.then(tau_proto::ObservationId::random);
        let normalized_tool_calls =
            declaration.map_or_else(NormalizedFinishedToolCalls::default, |declaration| {
                self.prepare_finished_response_tool_calls(
                    response,
                    &mut projection.tool_calls,
                    is_non_tool_prompt_surface,
                    tool_calls_with_non_tool_stop,
                    declaration,
                )
            });
        let successful = response.error.is_none()
            && response.failure_kind.is_none()
            && !matches!(
                response.stop_reason,
                ProviderStopReason::Length
                    | ProviderStopReason::Error
                    | ProviderStopReason::RepetitionDetected
            );
        let trailers = if successful && !missing_tool_calls && !is_non_tool_prompt_surface {
            self.take_response_trailers(cid, response, projection)
        } else {
            Vec::new()
        };
        let replies = if successful
            && !requested_tool_calls
            && !is_non_tool_prompt_surface
            // ToolCalls without declarations also ends the turn.
            && response.stop_reason != ProviderStopReason::Continue
            && !projection.contains_compaction
        {
            self.pending_cli_replies(cid)
        } else {
            Vec::new()
        };
        let inputs = OrdinaryPolicyInputs {
            requested_tool_calls,
            contains_compaction: projection.contains_compaction,
            continues_for_pending_message_wake: self
                .finished_side_conversation_continues_for_pending_message_wake(
                    cid,
                    response,
                    requested_tool_calls,
                    is_non_tool_ext_query,
                ),
            successful,
            next_prompt_index: output_length.next_prompt_index,
            input_tokens,
            replies,
        };
        let vetoed = trailers
            .iter()
            .any(|trailer| trailer.requires_main(self))
            .then(|| {
                // Reconstitute the original typed parts. An authorized run may
                // have included line endings owned by a now-vetoed control.
                let mut response = response.clone();
                response.output_items = tau_proto::response_trailer::provider_output(
                    &response.output_items,
                    &response.accepted_trailer_text,
                );
                response.accepted_trailer_text.clear();
                let mut projection =
                    terminal_response_projection::TerminalResponseProjection::from_response(
                        &response,
                    );
                let status = trailers.iter().any(|trailer| trailer.report().is_some());
                let attention = trailers.iter().any(|trailer| trailer.report().is_none());
                let remaining =
                    Self::project_response_trailers(&mut response, &mut projection, |trailer| {
                        !trailer.requires_main(self)
                            && if trailer.report().is_some() {
                                status
                            } else {
                                attention
                            }
                    });
                let policy =
                    self.prepare_ordinary_terminal_policy(cid, &mut response, &remaining, &inputs);
                Box::new(PreparedTrailerVeto {
                    response,
                    trailers: remaining,
                    policy,
                })
            });
        let policy = self.prepare_ordinary_terminal_policy(cid, response, &trailers, &inputs);
        let status_revocable = trailers
            .iter()
            .any(|trailer| trailer.report().is_some() && trailer.requires_main(self));
        // Cancellation strips all output, so even an inner round becomes an
        // unsuccessful final without tools, a continuation or a status report.
        // Use the prompt snapshot before cleanup and the cursor *after* any
        // successor reservation. Only admission may consume this alternative.
        let cancellation = (status_revocable
            || policy.final_status_challenged
            || requested_tool_calls
            || response.stop_reason == ProviderStopReason::Continue
            || output_length.plan.is_some())
        .then(|| {
            let status_was_available = self
                .prompt_coordination
                .prompt_runtime
                .trailer_prompts
                .status
                .contains(&response.agent_prompt_id);
            let automatic = if policy.final_status_challenged {
                policy.automatic.clone()
            } else {
                self.prepare_ordinary_automatic_decision(
                    cid,
                    response,
                    input_tokens,
                    terminal_policy_projection::TerminalPolicyProjection {
                        status_was_available: Some(status_was_available),
                        next_prompt_index: output_length.next_prompt_index,
                        ..Default::default()
                    },
                )
            };
            Box::new(gated_final::ProviderCancellation {
                automatic,
                status_was_available,
                is_non_tool_ext_query,
                source: None,
            })
        });
        PreparedOrdinaryProviderTerminal {
            requested_tool_calls,
            missing_tool_calls,
            normalized_tool_calls,
            output_length,
            trailers,
            is_non_tool_ext_query,
            policy,
            vetoed,
            status_revocable,
            cancellation,
        }
    }

    /// Plan one complete canonical candidate without consuming any live state.
    fn prepare_ordinary_terminal_policy(
        &self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        trailers: &[response_trailer::ResponseTrailer],
        inputs: &OrdinaryPolicyInputs,
    ) -> PreparedOrdinaryTerminalPolicy {
        let OrdinaryPolicyInputs {
            requested_tool_calls,
            contains_compaction,
            continues_for_pending_message_wake,
            successful,
            next_prompt_index,
            input_tokens,
            ref replies,
        } = *inputs;
        let report = trailers
            .iter()
            .rev()
            .find_map(response_trailer::ResponseTrailer::report);
        let (final_status_plan, status_was_available) = self
            .prepare_final_status_provider_terminal(
                cid,
                response,
                requested_tool_calls,
                trailers,
                replies.clone(),
            );
        let final_status_challenged = matches!(
            final_status_plan,
            ProviderTerminalPlan::FinalStatusGated(FinalStatusGatedPlan::Challenge(_))
        );
        response.final_status_disposition = if final_status_challenged {
            tau_proto::FinalStatusDisposition::Challenged
        } else {
            tau_proto::FinalStatusDisposition::Accepted
        };
        if final_status_challenged
            && let tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outer_turn_finish_owed,
                ..
            } = &mut response.output_length_disposition
        {
            *outer_turn_finish_owed = false;
        }
        // A challenge only needs a decision if cancellation replaces it.
        // Project that unsuccessful terminal without the candidate's trailer.
        let eager_decision_eligible = response.failure_kind
            != Some(tau_proto::ProviderFailureKind::OutputTooLarge)
            && response.stop_reason != ProviderStopReason::Continue
            && !requested_tool_calls
            && !contains_compaction
            && !continues_for_pending_message_wake
            && !response
                .failure_kind
                .is_some_and(tau_proto::ProviderFailureKind::is_capacity_rejection)
            && response.recovery_disposition == tau_proto::ContextRecoveryDisposition::None
            && !matches!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
            );
        let automatic = if eager_decision_eligible {
            self.prepare_ordinary_automatic_decision(
                cid,
                response,
                input_tokens,
                terminal_policy_projection::TerminalPolicyProjection {
                    status_was_available,
                    reported_phase: if final_status_challenged {
                        None
                    } else {
                        report.map(crate::WorkStatusReport::phase)
                    },
                    preserve_working: successful
                        && matches!(final_status_plan, ProviderTerminalPlan::Other),
                    next_prompt_index,
                },
            )
        } else {
            prepared_automatic_compaction_decision::PreparedAutomaticCompactionDecision::default()
        };
        if !final_status_challenged {
            response.automatic_compaction_decision = automatic.decision.clone();
        }
        PreparedOrdinaryTerminalPolicy {
            final_status_plan,
            status_was_available,
            final_status_challenged,
            continues_for_pending_message_wake,
            successful,
            automatic,
        }
    }

    /// Match the frozen prompt's policies using only the projected terminal
    /// status and accounting. Canceled output need not be cloned or parsed.
    fn prepare_ordinary_automatic_decision(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        input_tokens: Option<u64>,
        projection: terminal_policy_projection::TerminalPolicyProjection,
    ) -> prepared_automatic_compaction_decision::PreparedAutomaticCompactionDecision {
        let model = response
            .usage
            .as_ref()
            .and_then(|usage| usage.model.clone())
            .or_else(|| {
                self.prompt_coordination
                    .prompt_runtime
                    .models
                    .get(&response.agent_prompt_id)
                    .cloned()
            });
        let Some(model) = model else {
            return Default::default();
        };
        self.prepare_automatic_compaction_decision_after_terminal(
            cid,
            model,
            input_tokens
                .filter(|tokens| *tokens > 0)
                .map(tau_proto::TokenCount::new),
            Some(response.agent_prompt_id.clone()),
            self.prompt_coordination
                .prompt_runtime
                .compaction_policies
                .get(&response.agent_prompt_id)
                .unwrap_or(&BTreeMap::new()),
            projection,
        )
    }
}
