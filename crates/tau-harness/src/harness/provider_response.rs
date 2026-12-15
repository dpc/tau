//! Owns provider terminal normalization, telemetry, recovery, and response
//! continuation.
//!
//! Provider reports remain commit-gated except for the established eager
//! terminal effects preserved by this pipeline.

use super::*;

#[cfg(test)]
#[path = "provider_response_repetition_tests.rs"]
mod repetition_tests;

/// Prefer the closed stop reason over provider prose or missing failure
/// metadata.
fn provider_watch_failure_kind(
    response: &ProviderResponseFinished,
) -> Option<tau_proto::ProviderFailureKind> {
    if response.stop_reason == ProviderStopReason::RepetitionDetected {
        Some(tau_proto::ProviderFailureKind::RepetitionDetected)
    } else {
        response.failure_kind.or(response
            .error
            .as_ref()
            .map(|_| tau_proto::ProviderFailureKind::Unknown))
    }
}

/// Inspect a bounded semantic prefix without copying model text into the
/// advisory. Partial JSON here is only a detector sample, never dispatch input.
fn repetitive_tool_arguments(arguments: &CborValue) -> bool {
    if let CborValue::Text(text) = arguments {
        return tau_provider::repetition_guard::repetitive_tool_input(text);
    }
    let mut buffer = [0; 16 * 1024];
    let mut remaining = buffer.as_mut_slice();
    // A full slice ends serialization with WriteZero. JSON may still scan one
    // long string before writing; this bounds allocation and detector work,
    // not all serializer CPU. Normal call validation remains separate.
    let _ = serde_json::to_writer(&mut remaining, arguments);
    let remaining_len = remaining.len();
    let written = buffer.len() - remaining_len;
    // The byte budget may split a scalar. Ignore only that incomplete suffix.
    let prefix = buffer[..written]
        .utf8_chunks()
        .next()
        .map_or("", |chunk| chunk.valid());
    tau_provider::repetition_guard::repetitive_tool_input(prefix)
}

#[cfg(test)]
thread_local! {
    static PROVIDER_TERMINAL_TIMING_DIAGNOSTIC_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_provider_terminal_timing_diagnostic_visit() {
    PROVIDER_TERMINAL_TIMING_DIAGNOSTIC_VISITS.with(|visits| {
        visits.set(visits.get().saturating_add(1));
    });
}

/// Returns and clears test-only payload traversal performed by timing
/// diagnostics.
#[cfg(test)]
pub(super) fn take_provider_terminal_timing_diagnostic_visits() -> usize {
    PROVIDER_TERMINAL_TIMING_DIAGNOSTIC_VISITS.with(|visits| visits.replace(0))
}

/// Counts payload bytes traversed by the timing probe without serializing or
/// retaining provider content. Unknown structured provider items deliberately
/// contribute no bytes because the probe records only known typed work.
fn provider_terminal_timing_response_bytes(response: &ProviderResponseFinished) -> usize {
    #[cfg(test)]
    note_provider_terminal_timing_diagnostic_visit();
    response
        .output_items
        .iter()
        .map(|item| match item {
            ContextItem::Message(message) => message
                .content
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => text.len(),
                    _ => 0,
                })
                .sum(),
            ContextItem::ReasoningText(reasoning) => reasoning.text.len(),
            ContextItem::ToolCall(call) => match &call.arguments {
                CborValue::Text(text) => text.len(),
                _ => 0,
            },
            _ => 0,
        })
        .sum()
}

/// Counts typed tool-call items traversed by the timing probe.
fn provider_terminal_timing_tool_call_count(response: &ProviderResponseFinished) -> usize {
    #[cfg(test)]
    note_provider_terminal_timing_diagnostic_visit();
    response
        .output_items
        .iter()
        .filter(|item| matches!(item, ContextItem::ToolCall(_)))
        .count()
}

impl Harness {
    /// Clones one terminal response while recording only enabled, content-free
    /// work counters for the owning source-order phase.
    fn clone_finished_response_for_timing(
        &mut self,
        stage: provider_terminal_timing::ProviderTerminalStage,
        response: &ProviderResponseFinished,
    ) -> ProviderResponseFinished {
        if !self.runtime_io.provider_terminal_timing.is_active() {
            return response.clone();
        }
        self.runtime_io
            .provider_terminal_timing
            .require_stage(stage);
        self.runtime_io.provider_terminal_timing.start_stage(stage);
        let cloned = response.clone();
        self.runtime_io
            .provider_terminal_timing
            .record_response_clone(
                response.output_items.len(),
                provider_terminal_timing_tool_call_count(response),
                provider_terminal_timing_response_bytes(response),
            );
        self.runtime_io.provider_terminal_timing.finish_stage(stage);
        cloned
    }

    /// Enqueues one canonical response while retaining the established
    /// caller-owned route cleanup and completion behavior.
    fn enqueue_finished_response_for_timing(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
        response: &ProviderResponseFinished,
        completion: Option<AgentPublishCompletion>,
        notify_watchers: bool,
    ) {
        let event = Event::ProviderResponseFinished(self.clone_finished_response_for_timing(
            provider_terminal_timing::ProviderTerminalStage::CanonicalCandidateClone,
            response,
        ));
        self.runtime_io
            .provider_terminal_timing
            .start_stage(provider_terminal_timing::ProviderTerminalStage::CanonicalEnqueue);
        self.publish_event_for_agent_with_completion(
            cid,
            source,
            event,
            completion,
            notify_watchers,
        );
        self.runtime_io
            .provider_terminal_timing
            .finish_stage_if_open(
                provider_terminal_timing::ProviderTerminalStage::CanonicalEnqueue,
            );
    }

    #[cfg(test)]
    pub(super) fn handle_provider_response_finished(
        &mut self,
        response: ProviderResponseFinished,
    ) -> Result<(), HarnessError> {
        self.handle_provider_response_finished_from(None, response)
    }

    pub(super) fn handle_provider_response_finished_from(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        response: ProviderResponseFinished,
    ) -> Result<(), HarnessError> {
        self.prompt_coordination
            .compaction_runtime
            .images
            .remove(&response.agent_prompt_id);
        self.handle_provider_response_finished_inner(source, response, false)
    }

    /// Only the private worker completion may bypass reference verification.
    pub(super) fn handle_provider_response_finished_with_verified_images(
        &mut self,
        response: ProviderResponseFinished,
    ) -> Result<(), HarnessError> {
        self.handle_provider_response_finished_inner(Some(harness_connection_id()), response, true)
    }

    fn handle_provider_response_finished_inner(
        &mut self,
        source: Option<&tau_proto::ConnectionId>,
        mut response: ProviderResponseFinished,
        images_verified: bool,
    ) -> Result<(), HarnessError> {
        // Recovery authorization belongs exclusively to the harness. Provider
        // extensions share this wire type for transport, so discard any value
        // supplied across that trust boundary before evaluating eligibility.
        response.final_status_disposition = tau_proto::FinalStatusDisposition::Accepted;
        response.streamed_tool_items.clear();
        response.full_tool_call_displays.clear();
        response.accepted_trailer_text.clear();
        response.recovery_disposition = tau_proto::ContextRecoveryDisposition::None;
        response.output_length_disposition = tau_proto::OutputLengthDisposition::None;
        response.provider_attempt = tau_proto::ProviderAttempt::ONE;
        response.automatic_compaction_decision = None;
        response.context_limit_telemetry = None;
        response.estimated_api_cost_rates = None;
        response.estimated_api_cost_increment = None;
        if self
            .prompt_coordination
            .canceled_prompts
            .contains(&response.agent_prompt_id)
        {
            let cid = self
                .agent_id_for_prompt(&response.agent_prompt_id)
                .or_else(|| {
                    self.prompt_coordination
                        .standalone_accounting
                        .owners
                        .get(&response.agent_prompt_id)
                        .map(|owner| owner.cid.clone())
                });
            if let Some(cid) = cid
                && self
                    .prompt_coordination
                    .standalone_accounting
                    .owners
                    .contains_key(&response.agent_prompt_id)
            {
                self.assign_finished_response_agent_id(&cid, &mut response);
                self.account_early_standalone_terminal(&cid, &mut response, source);
            }
            self.discard_finished_response_if_canceled(&response.agent_prompt_id);
            return Ok(());
        }

        let Some(cid) = self
            .agent_id_for_prompt(&response.agent_prompt_id)
            .or_else(|| {
                self.prompt_coordination
                    .standalone_accounting
                    .owners
                    .get(&response.agent_prompt_id)
                    .map(|owner| owner.cid.clone())
            })
        else {
            self.emit_duplicate_finished_response_notice(&response.agent_prompt_id);
            return Ok(());
        };
        self.retire_uncertain_supersession_for_provider_terminal(&cid, &response.agent_prompt_id);
        if !self.assign_finished_response_agent_id(&cid, &mut response) {
            let Some(owner) = self
                .prompt_coordination
                .standalone_accounting
                .owners
                .get(&response.agent_prompt_id)
            else {
                return Ok(());
            };
            response.agent_id = owner.agent_id.clone();
        }
        let active_compaction_response = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .is_some_and(|agent| {
                matches!(
                    &agent.dispatch.activation_dispatch,
                    crate::agent::ActivationDispatchState::Running {
                        active_attempt_id: prompt_id,
                        ..
                    } if prompt_id == &response.agent_prompt_id
                )
            });
        if !active_compaction_response
            && self.is_finished_response_stale(&cid, &response.agent_prompt_id)
        {
            if self
                .prompt_coordination
                .standalone_accounting
                .owners
                .contains_key(&response.agent_prompt_id)
            {
                self.account_early_standalone_terminal(&cid, &mut response, source);
            }
            self.discard_finished_response_if_stale(&cid, &response, source);
            return Ok(());
        }
        // Only successful standalone replacements can preserve input-side
        // images. In particular a Length response can become a durable partial
        // narrative without ever passing replacement-window validation.
        if (!active_compaction_response || response.stop_reason != ProviderStopReason::EndTurn)
            && response
                .output_items
                .iter()
                .any(|item| !item.provider_content().is_empty())
        {
            compaction_image_admission::reject_compaction_images(&mut response);
        }
        if !images_verified
            && tau_proto::context_items_have_image_references(&response.output_items)
        {
            // Ordinary terminals still cannot inject input-side tool results.
            // Generic standalone windows may contain closed rounds, but only
            // actual-byte verification permits their boundary.
            if active_compaction_response
                && self
                    .begin_compaction_image_admission(&cid, &response)
                    .is_ok()
            {
                return Ok(());
            }
            compaction_image_admission::reject_compaction_images(&mut response);
        }
        // Cancellation, duplicate, and stale ownership checks deliberately run
        // before this aggregate pass so discarded provider output is never
        // cloned or concatenated.
        self.runtime_io
            .provider_terminal_timing
            .start_accepted_terminal();
        self.runtime_io
            .provider_terminal_timing
            .require_stage(provider_terminal_timing::ProviderTerminalStage::Projection);
        self.runtime_io
            .provider_terminal_timing
            .start_stage(provider_terminal_timing::ProviderTerminalStage::Projection);
        let mut projection =
            terminal_response_projection::TerminalResponseProjection::from_response(&response);
        self.runtime_io
            .provider_terminal_timing
            .finish_stage(provider_terminal_timing::ProviderTerminalStage::Projection);
        if self.runtime_io.provider_terminal_timing.is_active() {
            self.runtime_io.provider_terminal_timing.record_work(
                response.output_items.len(),
                projection.tool_calls.len(),
                provider_terminal_timing_response_bytes(&response),
            );
        }
        self.runtime_io
            .provider_terminal_timing
            .start_stage(provider_terminal_timing::ProviderTerminalStage::Normalize);
        let raw_response_contains_tool_calls = !projection.tool_calls.is_empty();
        // A tool-bearing response cannot acquire a second foreground round in
        // this AgentTree. Enforce that ownership boundary before attaching
        // telemetry or mutating usage, alerts, provider-watch state, or watcher
        // journals: rejected provider work must have no semantic side effects.
        let standalone_compaction = active_compaction_response
            || self
                .prompt_coordination
                .standalone_accounting
                .owners
                .contains_key(&response.agent_prompt_id)
            || self
                .prompt_coordination
                .prompt_runtime
                .operations
                .get(&response.agent_prompt_id)
                .is_some_and(|operation| {
                    operation.0 == tau_proto::PromptOperation::StandaloneCompaction
                });
        if standalone_compaction {
            response.dispatch_to_first_semantic_us = None;
        }
        let contains_private_compaction_output = projection.contains_private_compaction_output;
        if contains_private_compaction_output && !active_compaction_response {
            self.emit_harness_failure(
                "rejecting private local-compaction output outside its active standalone transaction",
            );
            response.output_items.clear();
            if standalone_compaction {
                self.account_early_standalone_terminal(&cid, &mut response, source);
                self.prompt_coordination
                    .compaction_runtime
                    .silent_failure_prompts
                    .insert(response.agent_prompt_id.clone());
                self.reject_standalone_compaction(
                    &cid,
                    &response,
                    StandaloneCompactionRejection::InvalidWindow,
                    source,
                );
                self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
            } else {
                self.terminalize_global_round_rejected_prompt(&cid, &response, source);
            }
            self.runtime_io
                .provider_terminal_timing
                .finish_stage_if_open(provider_terminal_timing::ProviderTerminalStage::Normalize);
            self.runtime_io
                .provider_terminal_timing
                .finish_accepted_terminal();
            return Ok(());
        }
        if !standalone_compaction
            && raw_response_contains_tool_calls
            && self.agent_has_open_foreground_tool_round(&cid)
        {
            let standalone = self
                .prompt_coordination
                .prompt_runtime
                .operations
                .remove(&response.agent_prompt_id)
                .is_some_and(|operation| {
                    operation.0 == tau_proto::PromptOperation::StandaloneCompaction
                })
                || active_compaction_response;
            self.emit_harness_failure(
                "rejecting provider response: agent tree already has an open foreground tool round",
            );
            if standalone {
                self.prompt_coordination
                    .compaction_runtime
                    .silent_failure_prompts
                    .insert(response.agent_prompt_id.clone());
                self.reject_standalone_compaction(
                    &cid,
                    &response,
                    StandaloneCompactionRejection::InvalidWindow,
                    source,
                );
                self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
            } else {
                self.terminalize_global_round_rejected_prompt(&cid, &response, source);
            }
            self.runtime_io
                .provider_terminal_timing
                .finish_stage_if_open(provider_terminal_timing::ProviderTerminalStage::Normalize);
            self.runtime_io
                .provider_terminal_timing
                .finish_accepted_terminal();
            return Ok(());
        }
        if active_compaction_response
            && !self.standalone_compaction_response_matches_current_branch(&cid, &response)
        {
            self.account_early_standalone_terminal(&cid, &mut response, source);
            self.fail_standalone_compaction(
                &cid,
                &response,
                tau_proto::StandaloneCompactionFailureReason::StaleBranch,
                source,
            );
            self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
            self.runtime_io
                .provider_terminal_timing
                .finish_stage_if_open(provider_terminal_timing::ProviderTerminalStage::Normalize);
            self.runtime_io
                .provider_terminal_timing
                .finish_accepted_terminal();
            return Ok(());
        }
        let standalone_terminal = standalone_compaction
            .then(|| self.classify_standalone_compaction_terminal(&cid, &response));
        if !standalone_compaction {
            self.clear_malformed_repetition_output(&mut response);
            if response.output_items.is_empty() {
                projection.clear_output();
            }
        }
        normalize_finished_response_cached_usage(&mut response);
        self.runtime_io
            .provider_terminal_timing
            .finish_stage(provider_terminal_timing::ProviderTerminalStage::Normalize);
        self.runtime_io
            .provider_terminal_timing
            .start_stage(provider_terminal_timing::ProviderTerminalStage::Accounting);
        let standalone_success = matches!(
            standalone_terminal,
            Some(ProviderTerminalPlan::StandaloneCompaction(
                StandaloneCompactionTerminalPlan::Accepted(_)
            ))
        );
        let refresh_success = response.error.is_none()
            && response.failure_kind.is_none()
            && matches!(
                response.stop_reason,
                ProviderStopReason::EndTurn
                    | ProviderStopReason::Continue
                    | ProviderStopReason::ToolCalls
                    | ProviderStopReason::Length
            );
        let input_tokens = response
            .usage
            .as_ref()
            .map(|usage| usage.prompt_sent_tokens);
        let cached_tokens = response
            .usage
            .as_ref()
            .map(|usage| usage.prompt_cached_tokens);
        let terminal_attempt = if standalone_compaction {
            self.prompt_coordination
                .standalone_accounting
                .highest_retry_attempt
                .get(&response.agent_prompt_id)
                .copied()
                .unwrap_or_default()
                .checked_add(1)
                .expect("retry authority reserves the final representable terminal")
        } else {
            self.target_agent_id_for_agent(&cid)
                .and_then(|agent_id| {
                    self.agent_runtime
                        .agent_watch
                        .provider_status
                        .get(agent_id.as_str())
                })
                .filter(|status| status.agent_prompt_id == response.agent_prompt_id)
                .and_then(|status| match status.state {
                    tau_proto::AgentWatchProviderState::Retrying { attempt, .. }
                    | tau_proto::AgentWatchProviderState::RecoveringContext { attempt }
                    | tau_proto::AgentWatchProviderState::TerminalError { attempt, .. }
                    | tau_proto::AgentWatchProviderState::TerminalIncomplete { attempt, .. } => {
                        Some(attempt)
                    }
                    tau_proto::AgentWatchProviderState::Blocked { .. }
                    | tau_proto::AgentWatchProviderState::DispatchUncertain { .. } => None,
                })
                .map_or(1, |attempt| attempt.saturating_add(1))
        };
        response.provider_attempt = tau_proto::ProviderAttempt::new(terminal_attempt)
            .expect("terminal attempt is one-based");
        response.context_limit_telemetry = self.prepare_finished_response_context_limit(&response);
        let mut terminal_plan = if !standalone_compaction || standalone_success {
            self.classify_reactive_context_recovery(&cid, &response, source)
        } else {
            ProviderTerminalPlan::Other
        };
        if matches!(
            terminal_plan,
            ProviderTerminalPlan::ReactiveContextRecovery(_)
        ) && self
            .session_runtime
            .agent_store
            .agent(response.agent_id.as_str())
            .is_some_and(|tree| tree.preceding_compaction_grew(&response.agent_prompt_id))
        {
            response.recovery_disposition =
                tau_proto::ContextRecoveryDisposition::CompactionGrowthStopped;
            response.error =
                Some("Compaction increased input size; automatic recovery stopped.".to_owned());
            terminal_plan = ProviderTerminalPlan::Other;
        }
        let reactive_recovery = matches!(
            terminal_plan,
            ProviderTerminalPlan::ReactiveContextRecovery(_)
        );
        if reactive_recovery {
            Self::prepare_reactive_context_recovery_fields(&mut response);
        }
        let prepared_accounting = self.prepare_provider_accounting(&mut response);
        let prepared_ordinary = (!standalone_compaction && !reactive_recovery)
            .then(|| self.prepare_ordinary_provider_terminal(&cid, &mut response, &mut projection));
        let prepared_standalone_accounting = standalone_compaction
            .then(|| self.admit_standalone_accounting(&response, standalone_success))
            .transpose()
            .inspect_err(|_| {
                self.runtime_io
                    .provider_terminal_timing
                    .finish_rejected_candidate()
            })?
            .flatten();
        let prepared_standalone_terminal = standalone_terminal.map(|terminal| {
            let ProviderTerminalPlan::StandaloneCompaction(plan) = terminal else {
                unreachable!("standalone classification returned an unrelated family");
            };
            self.prepare_standalone_terminal(&cid, &response, plan)
        });
        let selection = self.prompt_selection(&response.agent_prompt_id);
        let mode = selection.mode;
        response.streamed_tool_items = self
            .prompt_coordination
            .prompt_runtime
            .tool_specs
            .get(&response.agent_prompt_id)
            .map(|specs| {
                response
                    .output_items
                    .iter()
                    .enumerate()
                    .filter_map(|(index, item)| {
                        let ContextItem::ToolCall(call) = item else {
                            return None;
                        };
                        if !projection
                            .tool_calls
                            .iter()
                            .any(|invocation| invocation.id == call.call_id)
                        {
                            return None;
                        }
                        specs
                            .iter()
                            .any(|spec| {
                                self.direct_tool(mode, spec) && self.tool_model_visible_name(spec) == &call.name
                            // This is a text-only lane. Native image-bearing
                            // results retain their existing provider closure.
                            && spec.provider_media().is_none()
                            && spec.tags.iter().any(|tag| {
                                tag.as_str() == tau_proto::TOOL_OUTPUT_STREAM_TAG
                            })
                            })
                            .then(|| u32::try_from(index).ok())
                            .flatten()
                    })
                    .collect()
            })
            .unwrap_or_default();
        if mode == path_tau_config_settings::Codemode::ExecOnly {
            response.full_tool_call_displays = response
                .output_items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    let ContextItem::ToolCall(call) = item else {
                        return None;
                    };
                    let spec = self.resolve_enabled_tool_spec_for_prompt(
                        &call.name,
                        &response.agent_prompt_id,
                    )?;
                    if spec.name.as_str() != crate::codemode::NAME {
                        return None;
                    }
                    Some(crate::codemode::invocation_display(
                        u32::try_from(index).ok()?,
                        selection.interpreter,
                        &call.arguments,
                    ))
                })
                .collect();
        }
        // Every immediately output-bearing canonical field is now fixed.
        // Applying the prepared effects preserves their established source
        // order.
        let fits = match &prepared_standalone_terminal {
            Some(prepared_standalone_terminal::PreparedStandaloneTerminal::Accepted(Some((
                _,
                event,
            )))) => measure_provider_terminal((**event).clone()).1,
            Some(prepared_standalone_terminal::PreparedStandaloneTerminal::Rejected {
                failure: Some(failure),
                ..
            }) => {
                measure_provider_terminal(Event::AgentStandaloneCompactionFailed(
                    failure.failed.clone(),
                ))
                .1
            }
            _ => {
                let (event, fits) =
                    measure_provider_terminal(Event::ProviderResponseFinished(response));
                let Event::ProviderResponseFinished(measured) = event else {
                    unreachable!()
                };
                response = measured;
                fits
            }
        };
        if !fits {
            self.runtime_io
                .provider_terminal_timing
                .finish_rejected_candidate();
            if response.failure_kind == Some(tau_proto::ProviderFailureKind::OutputTooLarge) {
                return Err(HarnessError::Participant(
                    "bounded provider terminal cannot fit its routing/accounting identity".into(),
                ));
            }
            let mut fallback = tau_proto::ProviderResponseFinishedReport::from(response);
            if let Some(started) = self
                .session_runtime
                .agent_store
                .agent(fallback.agent_id.as_str())
                .and_then(|tree| tree.prompt_started(&fallback.agent_prompt_id))
            {
                fallback.originator = started.originator.clone();
            }
            // Reprepare from the original observed counters, not the normalized
            // projection or any of the discarded output-derived plans.
            if let Some(usage) = prepared_accounting.reported_usage {
                fallback.usage = Some(usage);
            }
            fallback.discard_oversized_output();
            return self.handle_provider_response_finished_inner(
                source,
                fallback.into_canonical(tau_proto::FinalStatusDisposition::Accepted),
                true,
            );
        }
        if refresh_success {
            self.complete_provider_probe(&cid, &response.agent_prompt_id);
        }
        if response.failure_kind == Some(tau_proto::ProviderFailureKind::OutputTooLarge) {
            self.publish_event(
                Some(harness_connection_id()),
                Event::ProviderResponseUpdated(tau_proto::ProviderResponseUpdated {
                    agent_prompt_id: response.agent_prompt_id.clone(),
                    agent_id: response.agent_id.clone(),
                    deltas: Vec::new(),
                    response_stats: None,
                    compaction: None,
                    status: Some(tau_proto::ProviderResponseStatusUpdate {
                        text: "Provider output was too large to deliver.".to_owned(),
                        clear_response: true,
                        retry: None,
                        native_tool: None,
                    }),
                    originator: response.originator.clone(),
                }),
            );
        }
        if !standalone_compaction || standalone_success {
            self.provider_runtime.cache_residency.finish_prompt(
                &response.agent_prompt_id,
                refresh_success,
                prepared_accounting
                    .reported_usage
                    .as_ref()
                    .or(response.usage.as_ref()),
            );
        }
        self.prompt_coordination
            .prompt_runtime
            .context_limits
            .remove(&response.agent_prompt_id);
        let assistant_text = projection.assistant_text;
        let response_contains_compaction = projection.contains_compaction;
        let response_owner_is_selected = self
            .agent_runtime
            .agent_registry
            .agents
            .get(&cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .and_then(|tree| {
                tree.unresolved_inference_through(&response.agent_prompt_id)
                    .map(|through| {
                        tree.is_ancestor_head(
                            through,
                            self.selected_head_for_agent(&cid)
                                .unwrap_or(tau_proto::AgentHead::Root),
                        )
                    })
            })
            .unwrap_or(standalone_compaction);
        if (!standalone_compaction || standalone_success) && response_owner_is_selected {
            self.update_finished_response_context_usage(
                Some(&cid),
                &response.agent_prompt_id,
                input_tokens,
                cached_tokens,
                source,
            );
        }

        let context_size_alerts = (!standalone_compaction || standalone_success)
            .then(|| {
                self.prompt_coordination
                    .prompt_runtime
                    .context_size_alerts
                    .remove(&response.agent_prompt_id)
            })
            .flatten()
            .unwrap_or_default();
        self.prompt_coordination
            .prompt_runtime
            .compaction_policies
            .remove(&response.agent_prompt_id);
        self.runtime_io
            .provider_terminal_timing
            .finish_stage(provider_terminal_timing::ProviderTerminalStage::Accounting);
        self.runtime_io
            .provider_terminal_timing
            .require_stage(provider_terminal_timing::ProviderTerminalStage::Classification);
        self.runtime_io
            .provider_terminal_timing
            .start_stage(provider_terminal_timing::ProviderTerminalStage::Classification);
        if reactive_recovery {
            self.runtime_io
                .provider_terminal_timing
                .finish_stage(provider_terminal_timing::ProviderTerminalStage::Classification);
            self.execute_provider_terminal_plan(
                &cid,
                &mut response,
                terminal_plan,
                prepared_accounting,
            );
            self.runtime_io
                .provider_terminal_timing
                .finish_accepted_terminal();
            return Ok(());
        }
        self.prompt_coordination
            .prompt_runtime
            .semantic_output
            .remove(&response.agent_prompt_id);
        let safe_failure_kind = provider_watch_failure_kind(&response);
        if !standalone_compaction
            && let Some(failure_kind) = safe_failure_kind
            && let Some(public_id) = self.ensure_agent_id_for_agent(&cid)
            && !self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| agent.turn.lifecycle_notification_only_turn)
        {
            let turn_generation = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .map_or(tau_proto::AgentOuterTurnGeneration::initial(), |agent| {
                    agent.turn.turn_generation
                });
            self.update_agent_watch_provider_status(
                &public_id,
                tau_proto::AgentWatchProviderStatusNotification {
                    session_id: self.session_runtime.current_session_id.clone(),
                    subscription_id: String::new(),
                    turn_generation,
                    agent_prompt_id: response.agent_prompt_id.clone(),
                    state: tau_proto::AgentWatchProviderState::TerminalError {
                        failure_kind,
                        attempt: response.provider_attempt.get(),
                    },
                    initial: false,
                },
            );
        } else if !standalone_compaction
            && response.error.is_none()
            && let Some(public_id) = self.ensure_agent_id_for_agent(&cid)
        {
            self.agent_runtime
                .agent_watch
                .provider_status
                .remove(public_id.as_str());
        }

        self.apply_finished_response_usage(
            &response,
            prepared_accounting.usage_prepared,
            prepared_accounting.reported_cache_read_ceiling,
            !standalone_compaction,
        );
        self.apply_finished_response_estimated_cost(
            &cid,
            &response,
            source,
            !standalone_compaction,
            prepared_accounting.cost,
        );
        if standalone_compaction {
            self.apply_standalone_accounting(&response, prepared_standalone_accounting);
        }
        let prompt_operation = self
            .prompt_coordination
            .prompt_runtime
            .operations
            .remove(&response.agent_prompt_id)
            .unwrap_or_default();
        if prompt_operation.0 == tau_proto::PromptOperation::StandaloneCompaction
            || standalone_compaction
        {
            self.runtime_io
                .provider_terminal_timing
                .finish_stage_if_open(
                    provider_terminal_timing::ProviderTerminalStage::Classification,
                );
            self.reduce_standalone_compaction_terminal(EagerStandaloneCompactionTerminal {
                cid: &cid,
                plan: prepared_standalone_terminal
                    .expect("standalone compaction was prepared before mutation"),
                response: &response,
                source,
            });
            self.runtime_io
                .provider_terminal_timing
                .finish_stage_if_open(
                    provider_terminal_timing::ProviderTerminalStage::Classification,
                );
            self.runtime_io
                .provider_terminal_timing
                .finish_accepted_terminal();
            return Ok(());
        }
        let prepared_ordinary_provider_terminal::PreparedOrdinaryProviderTerminal {
            requested_tool_calls,
            missing_tool_calls,
            mut normalized_tool_calls,
            output_length,
            final_status_plan,
            trailers,
            status_was_available,
            final_status_challenged,
            continues_for_pending_message_wake,
            is_non_tool_ext_query,
            successful,
            automatic,
        } = prepared_ordinary.expect("ordinary canonical terminal was prepared before effects");
        if requested_tool_calls
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            agent.turn.terminal_context_size_alerts = context_size_alerts.clone();
        }
        if missing_tool_calls {
            self.emit_info(&format!(
                "agent response {} reported tool calls but contained none; treating it as end_turn",
                response.agent_prompt_id
            ));
        }
        self.apply_output_length_preparation(&cid, output_length);
        if let Some(status_was_available) = status_was_available
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            agent.turn.terminal_status_was_available = status_was_available;
        }
        if !requested_tool_calls
            && !final_status_challenged
            && response.stop_reason != ProviderStopReason::Continue
            && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(&cid)
        {
            agent.turn.terminal_notice_eligible = successful;
            agent.turn.terminal_outer_turn_id = agent.turn.outer_turn.owned_id().cloned();
            agent.turn.terminal_context_size_alerts = context_size_alerts.clone();
        }
        self.apply_automatic_compaction_preparation(&cid, automatic);
        self.runtime_io
            .provider_terminal_timing
            .finish_stage_if_open(provider_terminal_timing::ProviderTerminalStage::Classification);
        let completion = match final_status_plan {
            ProviderTerminalPlan::FinalStatusGated(FinalStatusGatedPlan::Challenge) => {
                Some(AgentPublishCompletion::GatedFinal {
                    response_trailers: Vec::new(),
                    batch_parent: self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&cid)
                        .and_then(|agent| agent.identity.head)
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                    disposition: GatedFinalDisposition::Challenge,
                    owned_publication: None,
                })
            }
            ProviderTerminalPlan::FinalStatusGated(FinalStatusGatedPlan::Accept) => {
                Some(AgentPublishCompletion::GatedFinal {
                    response_trailers: Vec::new(),
                    batch_parent: self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(&cid)
                        .and_then(|agent| agent.identity.head)
                        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                    disposition: GatedFinalDisposition::Accept {
                        terminal: Box::new(CommittedGatedFinal {
                            response: self.clone_finished_response_for_timing(
                                provider_terminal_timing::ProviderTerminalStage::RetainedPlanClone,
                                &response,
                            ),
                            response_contains_compaction,
                            input_tokens,
                            context_size_alerts: context_size_alerts.clone(),
                            is_non_tool_ext_query,
                            source: source.cloned(),
                            tool_effect: CommittedOutputLengthToolEffect::None,
                            reducer: CommittedGatedFinalReducer::Shared,
                        }),
                    },
                    owned_publication: None,
                })
            }
            ProviderTerminalPlan::StandaloneCompaction(_) => {
                unreachable!("standalone classification returns before shared terminal accounting")
            }
            ProviderTerminalPlan::ReactiveContextRecovery(_) => {
                unreachable!("reactive recovery returns before final-status classification")
            }
            ProviderTerminalPlan::AutomaticCompactionOrPendingMessageWake(_) => {
                unreachable!("commit-gated classification runs after final-status classification")
            }
            ProviderTerminalPlan::OutputLengthContinuationSource(_) => {
                unreachable!("output-length classification runs after final-status classification")
            }
            ProviderTerminalPlan::OutputLengthContinuationTerminal(_) => {
                unreachable!(
                    "output-length terminal classification runs after source classification"
                )
            }
            ProviderTerminalPlan::SideConversation(_) => {
                unreachable!("side-conversation classification runs after response publication")
            }
            ProviderTerminalPlan::Other => None,
        };
        let commit_gated_owns_terminal = completion.is_none()
            && (response.automatic_compaction_decision.is_some()
                || continues_for_pending_message_wake);
        let commit_gated_plan =
            Self::classify_automatic_compaction_or_pending_message_wake_terminal(
                AutomaticCompactionOrPendingMessageWakeClassification {
                    final_status_owned: completion.is_some(),
                    automatic_compaction_owned: response.automatic_compaction_decision.is_some(),
                    continues_for_pending_message_wake,
                    tool_effect: if commit_gated_owns_terminal && requested_tool_calls {
                        CommittedOutputLengthToolEffect::Dispatch(std::mem::take(
                            &mut normalized_tool_calls,
                        ))
                    } else {
                        CommittedOutputLengthToolEffect::None
                    },
                },
            );
        let completion = match commit_gated_plan {
            ProviderTerminalPlan::AutomaticCompactionOrPendingMessageWake(
                AutomaticCompactionOrPendingMessageWakePlan { tool_effect },
            ) => Some(AgentPublishCompletion::GatedFinal {
                response_trailers: Vec::new(),
                batch_parent: self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .and_then(|agent| agent.identity.head)
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                disposition: GatedFinalDisposition::Accept {
                    terminal: Box::new(CommittedGatedFinal {
                        response: self.clone_finished_response_for_timing(
                            provider_terminal_timing::ProviderTerminalStage::RetainedPlanClone,
                            &response,
                        ),
                        response_contains_compaction,
                        input_tokens,
                        context_size_alerts: context_size_alerts.clone(),
                        is_non_tool_ext_query,
                        source: source.cloned(),
                        tool_effect,
                        reducer:
                            CommittedGatedFinalReducer::AutomaticCompactionOrPendingMessageWake,
                    }),
                },
                owned_publication: None,
            }),
            ProviderTerminalPlan::Other => completion,
            ProviderTerminalPlan::StandaloneCompaction(_)
            | ProviderTerminalPlan::ReactiveContextRecovery(_)
            | ProviderTerminalPlan::FinalStatusGated(_)
            | ProviderTerminalPlan::OutputLengthContinuationSource(_)
            | ProviderTerminalPlan::OutputLengthContinuationTerminal(_)
            | ProviderTerminalPlan::SideConversation(_) => {
                unreachable!("earlier provider-terminal family reached commit-gated classification")
            }
        };
        let output_length_source_plan = self.classify_output_length_continuation_source_terminal(
            OutputLengthContinuationSourceClassification {
                response: &response,
                assistant_text: assistant_text.as_deref(),
            },
        );
        let completion = match output_length_source_plan {
            ProviderTerminalPlan::OutputLengthContinuationSource(
                OutputLengthContinuationSourcePlan { reducer },
            ) => Some(AgentPublishCompletion::OutputLengthContinuation {
                batch_parent: self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .and_then(|agent| agent.identity.head)
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                reducer,
                owned_publication: None,
            }),
            ProviderTerminalPlan::Other => completion,
            ProviderTerminalPlan::StandaloneCompaction(_)
            | ProviderTerminalPlan::ReactiveContextRecovery(_)
            | ProviderTerminalPlan::FinalStatusGated(_)
            | ProviderTerminalPlan::AutomaticCompactionOrPendingMessageWake(_)
            | ProviderTerminalPlan::OutputLengthContinuationTerminal(_)
            | ProviderTerminalPlan::SideConversation(_) => {
                unreachable!(
                    "earlier provider-terminal family reached output-length source classification"
                )
            }
        };
        let output_length_terminal_plan = Self::classify_output_length_continuation_terminal(
            OutputLengthContinuationTerminalClassification {
                final_status_challenged,
                response: &response,
            },
        );
        let completion = match output_length_terminal_plan {
            ProviderTerminalPlan::OutputLengthContinuationTerminal(
                OutputLengthContinuationTerminalPlan { reducer },
            ) => Some(AgentPublishCompletion::GatedFinal {
                response_trailers: Vec::new(),
                batch_parent: self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .and_then(|agent| agent.identity.head)
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                disposition: GatedFinalDisposition::Accept {
                    terminal: Box::new(CommittedGatedFinal {
                        response: self.clone_finished_response_for_timing(
                            provider_terminal_timing::ProviderTerminalStage::RetainedPlanClone,
                            &response,
                        ),
                        response_contains_compaction,
                        input_tokens,
                        context_size_alerts: context_size_alerts.clone(),
                        is_non_tool_ext_query,
                        source: source.cloned(),
                        tool_effect: if requested_tool_calls {
                            CommittedOutputLengthToolEffect::Dispatch(std::mem::take(
                                &mut normalized_tool_calls,
                            ))
                        } else {
                            CommittedOutputLengthToolEffect::None
                        },
                        reducer,
                    }),
                },
                owned_publication: None,
            }),
            ProviderTerminalPlan::Other => completion,
            ProviderTerminalPlan::StandaloneCompaction(_)
            | ProviderTerminalPlan::ReactiveContextRecovery(_)
            | ProviderTerminalPlan::FinalStatusGated(_)
            | ProviderTerminalPlan::AutomaticCompactionOrPendingMessageWake(_)
            | ProviderTerminalPlan::OutputLengthContinuationSource(_)
            | ProviderTerminalPlan::SideConversation(_) => {
                unreachable!(
                    "earlier provider-terminal family reached output-length terminal classification"
                )
            }
        };
        // Every terminal owns its post-commit effects, including plain
        // responses without final-status or compaction policy. Offering
        // publication is not acceptance: interception and persistence
        // admission may both defer it.
        let completion = completion.or_else(|| {
            Some(AgentPublishCompletion::GatedFinal {
                response_trailers: Vec::new(),
                batch_parent: self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(&cid)
                    .and_then(|agent| agent.identity.head)
                    .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                disposition: GatedFinalDisposition::Accept {
                    terminal: Box::new(CommittedGatedFinal {
                        response: self.clone_finished_response_for_timing(
                            provider_terminal_timing::ProviderTerminalStage::RetainedPlanClone,
                            &response,
                        ),
                        response_contains_compaction,
                        input_tokens,
                        context_size_alerts: context_size_alerts.clone(),
                        is_non_tool_ext_query,
                        source: source.cloned(),
                        tool_effect: if requested_tool_calls {
                            CommittedOutputLengthToolEffect::Dispatch(std::mem::take(
                                &mut normalized_tool_calls,
                            ))
                        } else {
                            CommittedOutputLengthToolEffect::None
                        },
                        reducer: CommittedGatedFinalReducer::Ordinary,
                    }),
                },
                owned_publication: None,
            })
        });
        let mut completion = completion;
        if let Some(AgentPublishCompletion::GatedFinal {
            response_trailers, ..
        }) = &mut completion
        {
            *response_trailers = trailers;
        }
        self.publish_finished_response_for_agent(&cid, source, &response, completion, false);
        if !requested_tool_calls {
            self.clear_prompt_tool_snapshot(&response.agent_prompt_id);
        }
        self.runtime_io
            .provider_terminal_timing
            .finish_accepted_terminal();
        Ok(())
    }

    /// Normalize and publish billing for a dispatched terminal rejected before
    /// the ordinary standalone terminal reducer.
    pub(super) fn account_early_standalone_terminal(
        &mut self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let terminal_attempt = self
            .prompt_coordination
            .standalone_accounting
            .highest_retry_attempt
            .get(&response.agent_prompt_id)
            .copied()
            .unwrap_or_default()
            .checked_add(1)
            .expect("retry authority reserves the final representable terminal");
        response.provider_attempt = tau_proto::ProviderAttempt::new(terminal_attempt)
            .expect("standalone terminal attempt is one-based");
        normalize_finished_response_cached_usage(response);
        let accounting = self.prepare_provider_accounting(response);
        let prepared = match self.admit_standalone_accounting(response, false) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.runtime_io
                    .publication
                    .pending_error
                    .get_or_insert(error);
                return;
            }
        };
        self.apply_finished_response_usage(
            response,
            accounting.usage_prepared,
            accounting.reported_cache_read_ceiling,
            false,
        );
        self.apply_finished_response_estimated_cost(cid, response, source, false, accounting.cost);
        self.apply_standalone_accounting(response, prepared);
    }

    /// Captures immutable, content-free native context-limit evidence
    /// immediately before provider dispatch.
    pub(super) fn prompt_context_limit_snapshot(
        &self,
        cid: &AgentId,
        model: &ModelId,
        operation: tau_proto::PromptOperation,
    ) -> PromptContextLimitSnapshot {
        let advertised_context_window = self
            .provider_runtime
            .model_info
            .get(model)
            .map(tau_proto::ProviderModelInfo::input_token_limit)
            .filter(|window| *window > tau_proto::TokenCount::ZERO);
        let transcript_delta_bytes = self.agent_runtime.agent_registry.agents.get(cid).map_or(
            Some(tau_proto::ByteCount::ZERO),
            |agent| {
                self.transcript_growth_since(
                    agent.identity.agent_id.as_deref(),
                    agent.identity.head,
                    agent.execution.context_usage_head,
                )
                .serialized_bytes
            },
        );
        let role_compaction = self
            .config
            .available_roles
            .get(&self.role_name_for_agent_id(cid))
            .and_then(|role| role.inference_compaction)
            .unwrap_or(path_tau_config_settings::RoleCompaction::ProviderDefault);
        let (compaction_threshold, compaction_policy) = match role_compaction {
            path_tau_config_settings::RoleCompaction::Threshold(value) => (
                Some(tau_proto::TokenCount::new(value)),
                tau_proto::ContextLimitCompactionPolicy::Threshold,
            ),
            path_tau_config_settings::RoleCompaction::Reserve(reserve) => (
                compaction_threshold_from_reserve(
                    model,
                    self.provider_runtime.model_info.get(model),
                    reserve,
                )
                .map(Some)
                .expect("compaction reserve was validated before prompt dispatch"),
                tau_proto::ContextLimitCompactionPolicy::Threshold,
            ),
            path_tau_config_settings::RoleCompaction::ProviderDefault => (
                self.provider_runtime
                    .model_info
                    .get(model)
                    .and_then(|info| info.standalone_compaction_threshold),
                tau_proto::ContextLimitCompactionPolicy::ProviderDefault,
            ),
            path_tau_config_settings::RoleCompaction::Disabled => {
                (None, tau_proto::ContextLimitCompactionPolicy::Disabled)
            }
        };
        PromptContextLimitSnapshot {
            model: model.clone(),
            operation,
            transcript_delta_bytes,
            advertised_context_window,
            compaction_threshold,
            compaction_policy,
        }
    }

    pub(super) fn transcript_growth_since(
        &self,
        agent_id: Option<&str>,
        head: Option<NodeId>,
        usage_head: Option<NodeId>,
    ) -> TranscriptGrowth {
        agent_id
            .and_then(|id| self.session_runtime.agent_store.agent(id))
            .map_or(
                TranscriptGrowth {
                    serialized_bytes: Some(tau_proto::ByteCount::ZERO),
                },
                |tree| {
                    let ids = tree.branch_node_ids_from(head);
                    let first = usage_head
                        .and_then(|baseline| ids.iter().position(|id| *id == baseline))
                        .map_or(0, |index| index.saturating_add(1));
                    let entries = ids[first..]
                        .iter()
                        .filter_map(|id| tree.node(*id))
                        .map(|node| &node.entry)
                        .collect::<Vec<_>>();
                    TranscriptGrowth {
                        serialized_bytes: transcript_growth(entries).serialized_bytes,
                    }
                },
            )
    }

    #[cfg(test)]
    pub(super) fn attach_context_limit_telemetry(
        &mut self,
        response: &mut ProviderResponseFinished,
    ) {
        let telemetry = self.prepare_finished_response_context_limit(response);
        self.prompt_coordination
            .prompt_runtime
            .context_limits
            .remove(&response.agent_prompt_id);
        if let Some(telemetry) = telemetry {
            response.context_limit_telemetry = Some(telemetry);
        }
    }

    /// Prepare dispatch-owned telemetry without consuming its prompt snapshot.
    pub(super) fn prepare_finished_response_context_limit(
        &self,
        response: &ProviderResponseFinished,
    ) -> Option<tau_proto::ContextLimitTelemetry> {
        if response.failure_kind != Some(tau_proto::ProviderFailureKind::ContextWindowExceeded) {
            return None;
        }
        let snapshot = self
            .prompt_coordination
            .prompt_runtime
            .context_limits
            .get(&response.agent_prompt_id)?;
        let provider_input_tokens = response
            .usage
            .as_ref()
            .map(|usage| tau_proto::TokenCount::new(usage.prompt_sent_tokens));
        let observation =
            context_limit_observation(provider_input_tokens, snapshot.advertised_context_window);
        Some(tau_proto::ContextLimitTelemetry {
            model: snapshot.model.clone(),
            operation: snapshot.operation,
            transcript_delta_bytes: snapshot.transcript_delta_bytes,
            advertised_context_window: snapshot.advertised_context_window,
            provider_input_tokens,
            compaction_threshold: snapshot.compaction_threshold,
            compaction_policy: snapshot.compaction_policy,
            recovery_eligible: false,
            action: tau_proto::ContextLimitAction::Terminal,
            observation,
        })
    }

    /// Classify one terminal exhaustively at the reactive-recovery family
    /// boundary without applying terminal effects.
    pub(super) fn classify_reactive_context_recovery(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        source: Option<&tau_proto::ConnectionId>,
    ) -> ProviderTerminalPlan {
        if !response
            .failure_kind
            .is_some_and(tau_proto::ProviderFailureKind::is_capacity_rejection)
            || response.stop_reason != ProviderStopReason::Error
            || !response.output_items.is_empty()
            || self
                .prompt_coordination
                .prompt_runtime
                .semantic_output
                .contains(&response.agent_prompt_id)
            || self
                .prompt_coordination
                .prompt_runtime
                .operations
                .get(&response.agent_prompt_id)
                .map(|operation| operation.0)
                != Some(tau_proto::PromptOperation::Inference)
        {
            return ProviderTerminalPlan::Other;
        }
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.clone())
        else {
            return ProviderTerminalPlan::Other;
        };
        let Some(tree) = self.session_runtime.agent_store.agent(agent_id.as_str()) else {
            return ProviderTerminalPlan::Other;
        };
        let Some(tau_core::InferenceDispatchRecovery::DispatchUncertain(checkpoint)) =
            tree.inference_dispatch_recovery()
        else {
            return ProviderTerminalPlan::Other;
        };
        let model = checkpoint.model.clone();
        let current_head = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.head)
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        let selected_or_continuation_model_matches = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| {
                self.model_for_agent_role(agent).as_ref() == Some(&model)
                    || agent
                        .turn
                        .output_length_continuation
                        .owns_prompt_model(&response.agent_prompt_id, &model)
            });
        if checkpoint.operation != tau_proto::PromptOperation::Inference
            || checkpoint.agent_prompt_id != response.agent_prompt_id
            || self
                .prompt_coordination
                .prompt_runtime
                .models
                .get(&response.agent_prompt_id)
                != Some(&model)
            || !selected_or_continuation_model_matches
            || !tree.is_ancestor_head(checkpoint.through, current_head)
            || self.durable_recovery_blocks_automatic_for_terminal(
                agent_id.as_str(),
                &model,
                current_head,
                Some(&response.agent_prompt_id),
            )
            || !self
                .provider_runtime
                .model_info
                .get(&model)
                .is_some_and(|info| info.supports_standalone_compaction)
        {
            return ProviderTerminalPlan::Other;
        }
        let role_name = self.role_name_for_agent_id(cid);
        if self
            .config
            .available_roles
            .get(&role_name)
            .and_then(|role| role.inference_compaction)
            == Some(path_tau_config_settings::RoleCompaction::Disabled)
        {
            return ProviderTerminalPlan::Other;
        }

        ProviderTerminalPlan::ReactiveContextRecovery(Box::new(ReactiveContextRecoveryPlan {
            checkpoint,
            source: source.cloned(),
        }))
    }

    /// Execute the narrow eager bundle and enqueue the exact canonical
    /// candidate for one classified provider-terminal plan.
    pub(super) fn execute_provider_terminal_plan(
        &mut self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        plan: ProviderTerminalPlan,
        accounting: prepared_provider_accounting::PreparedProviderAccounting,
    ) -> bool {
        let plan = match plan {
            ProviderTerminalPlan::ReactiveContextRecovery(plan) => plan,
            ProviderTerminalPlan::StandaloneCompaction(_) => {
                unreachable!("standalone classification returns before reactive recovery")
            }
            ProviderTerminalPlan::FinalStatusGated(_) => {
                unreachable!("final-status classification runs after shared terminal accounting")
            }
            ProviderTerminalPlan::AutomaticCompactionOrPendingMessageWake(_) => {
                unreachable!("commit-gated classification runs after shared terminal accounting")
            }
            ProviderTerminalPlan::OutputLengthContinuationSource(_) => {
                unreachable!("output-length classification runs after shared terminal accounting")
            }
            ProviderTerminalPlan::OutputLengthContinuationTerminal(_) => {
                unreachable!(
                    "output-length terminal classification runs after shared terminal accounting"
                )
            }
            ProviderTerminalPlan::SideConversation(_) => {
                unreachable!(
                    "side-conversation classification runs after shared terminal accounting"
                )
            }
            ProviderTerminalPlan::Other => return false,
        };
        let ReactiveContextRecoveryPlan { checkpoint, source } = *plan;
        self.apply_finished_response_usage(
            response,
            accounting.usage_prepared,
            accounting.reported_cache_read_ceiling,
            true,
        );
        self.apply_finished_response_estimated_cost(
            cid,
            response,
            source.as_ref(),
            true,
            accounting.cost,
        );
        self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && agent.dispatch.in_flight_prompt.as_ref() == Some(&response.agent_prompt_id)
        {
            agent.dispatch.in_flight_prompt = None;
        }
        self.enqueue_finished_response_for_timing(
            cid,
            source.as_ref(),
            response,
            Some(AgentPublishCompletion::ReactiveContextRecovery {
                reducer: CommittedReactiveContextRecovery {
                    checkpoint,
                    source: source.clone(),
                },
                owned_publication: None,
            }),
            false,
        );
        true
    }

    /// Attach reactive authority only to a response already classified
    /// eligible.
    fn prepare_reactive_context_recovery_fields(response: &mut ProviderResponseFinished) {
        response.recovery_disposition =
            tau_proto::ContextRecoveryDisposition::ReactiveCompactionPlanned;
        if let Some(telemetry) = response.context_limit_telemetry.as_mut() {
            telemetry.recovery_eligible = true;
            telemetry.action = tau_proto::ContextLimitAction::ReactiveCompactionPlanned;
        }
    }

    /// Reconciles durable planned recoveries after provider discovery makes
    /// model capability authoritative.
    pub(super) fn reconcile_pending_context_recoveries(&mut self, absence_is_authoritative: bool) {
        let pending = self
            .agent_runtime
            .agent_registry
            .agents
            .iter()
            .filter_map(|(cid, agent)| match &agent.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::ContextRecoveryPending {
                    checkpoint,
                } => Some((cid.clone(), checkpoint.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();
        for (cid, checkpoint) in pending {
            let model = &checkpoint.model;
            if !self.provider_runtime.model_info.contains_key(model) && !absence_is_authoritative {
                continue;
            }
            let capability_matches = self
                .provider_runtime
                .model_info
                .get(model)
                .is_some_and(|info| info.supports_standalone_compaction);
            let selected_or_continuation_model_matches = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .is_some_and(|agent| {
                    self.model_for_agent_role(agent).as_ref() == Some(model)
                        || agent
                            .turn
                            .output_length_continuation
                            .owns_prompt_model(&checkpoint.agent_prompt_id, model)
                });
            let policy_allows = self
                .config
                .available_roles
                .get(&self.role_name_for_agent_id(&cid))
                .and_then(|role| role.inference_compaction)
                != Some(path_tau_config_settings::RoleCompaction::Disabled);
            let branch_matches = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .is_some_and(|tree| {
                    tree.is_ancestor_head(
                        checkpoint.through,
                        self.agent_runtime
                            .agent_registry
                            .agents
                            .get(&cid)
                            .and_then(|agent| agent.identity.head)
                            .map_or(AgentHead::Root, AgentHead::Node),
                    )
                });
            let matching_failure_suppresses = self
                .agent_runtime
                .agent_registry
                .agents
                .get(&cid)
                .and_then(|agent| {
                    let agent_id = agent.identity.agent_id.as_deref()?;
                    let current_head = agent.identity.head.map_or(AgentHead::Root, AgentHead::Node);
                    Some(self.durable_recovery_blocks_automatic(agent_id, model, current_head))
                })
                .unwrap_or(true);
            if selected_or_continuation_model_matches
                && capability_matches
                && policy_allows
                && branch_matches
                && !matching_failure_suppresses
            {
                self.start_reactive_compaction_for_checkpoint(&cid, &checkpoint, None);
            } else {
                self.terminalize_replay_blocked_context_recovery(
                    &cid,
                    &checkpoint,
                    tau_proto::StandaloneCompactionFailureReason::StaleBranch,
                );
            }
        }
    }

    /// Claims and categorically fails an unclaimed recovery without dispatching
    /// remote work when replay-time authority checks no longer match.
    pub(super) fn terminalize_replay_blocked_context_recovery(
        &mut self,
        cid: &AgentId,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
        reason: tau_proto::StandaloneCompactionFailureReason,
    ) {
        let Some((agent_id, model, cut, originator, next)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| {
                Some((
                    agent.identity.agent_id.clone()?,
                    checkpoint.model.clone(),
                    checkpoint.activation_cut,
                    agent.identity.originator.clone(),
                    agent.dispatch.next_prompt_index,
                ))
            })
        else {
            return;
        };
        let transaction_id = tau_proto::CompactionTransactionId::parse(format!("ct-{next}"))
            .expect("generated compaction transaction id is valid");
        let compact_prompt_id = tau_proto::AgentPromptId::parse(format!("ap-{agent_id}-{next}"))
            .expect("known-safe AgentPromptId must be valid");
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.next_prompt_index = agent.dispatch.next_prompt_index.saturating_add(1);
        }
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.activation_dispatch =
                path_crate_agent::ActivationDispatchState::ContextRecoveryClaimPending {
                    checkpoint: checkpoint.clone(),
                    transaction_id: transaction_id.clone(),
                };
        }
        self.prompt_coordination
            .compaction_runtime
            .suppress_start_for_queued_terminal(agent_id.clone(), transaction_id.clone());
        let failure = tau_proto::AgentStandaloneCompactionFailed {
            agent_id: agent_id.clone(),
            transaction_id: transaction_id.clone(),
            cut,
            reason,
            resume_through: Some(checkpoint.through),
            context_retreat: None,
            output_length_continuation: None,
            incomplete_response: None,
        };
        self.publish_event_for_agent_with_completion(
            cid,
            None,
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                agent_id,
                transaction_id: transaction_id.clone(),
                compact_prompt_id,
                cut,
                resume_through: Some(checkpoint.through),
                model,
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                originator,
                supersedes: None,
                trigger: tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                    failed_agent_prompt_id: checkpoint.agent_prompt_id.clone(),
                },
            }),
            Some(AgentPublishCompletion::ReactiveContextRecoveryStart {
                checkpoint: checkpoint.clone(),
                failure_after_commit: Some(Box::new(failure)),
                owned_publication: None,
            }),
            false,
        );
        self.emit_info_important(&format!(
            "context recovery for restored agent `{cid}` is blocked by changed model, capability, policy, or branch; retry explicitly"
        ));
    }

    /// Publishes the unique durable compaction claim for a planned recovery.
    pub(super) fn start_reactive_compaction_for_checkpoint(
        &mut self,
        cid: &AgentId,
        checkpoint: &tau_proto::AgentInferenceDispatchStarted,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let model = checkpoint.model.clone();
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.clone())
        else {
            return;
        };
        let next = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map_or(0, |agent| agent.dispatch.next_prompt_index);
        let active_head = self
            .selected_head_for_agent(cid)
            .unwrap_or(checkpoint.through);
        let cut = self.closed_provider_prefix_for_agent(&agent_id, active_head);
        let transaction_id = tau_proto::CompactionTransactionId::parse(format!("ct-{next}"))
            .expect("generated compaction transaction id is valid");
        let compact_prompt_id = tau_proto::AgentPromptId::parse(format!("ap-{agent_id}-{next}"))
            .expect("known-safe AgentPromptId must be valid");
        let originator = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map_or_else(PromptOriginator::default, |agent| {
                agent.identity.originator.clone()
            });
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.dispatch.next_prompt_index = agent.dispatch.next_prompt_index.saturating_add(1);
            agent.dispatch.activation_dispatch =
                path_crate_agent::ActivationDispatchState::ContextRecoveryClaimPending {
                    checkpoint: checkpoint.clone(),
                    transaction_id: transaction_id.clone(),
                };
        }
        let trigger = tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
            failed_agent_prompt_id: checkpoint.agent_prompt_id.clone(),
        };
        let supersedes = None;
        self.publish_event_for_agent_with_completion(
            cid,
            source,
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                agent_id,
                transaction_id: transaction_id.clone(),
                compact_prompt_id,
                cut,
                resume_through: Some(active_head),
                model,
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                originator,
                supersedes,
                trigger,
            }),
            Some(AgentPublishCompletion::ReactiveContextRecoveryStart {
                checkpoint: checkpoint.clone(),
                failure_after_commit: None,
                owned_publication: None,
            }),
            false,
        );
    }

    /// Append the exact retreat successor pre-minted by a committed typed
    /// context rejection. The retained completion retries the same immutable
    /// event after append rejection; replay calls this only while the successor
    /// remains absent from the core projection.
    pub(super) fn start_context_retreat_from_plan(
        &mut self,
        cid: &AgentId,
        failed: &tau_proto::AgentStandaloneCompactionFailed,
        plan: tau_proto::ContextRetreatPlan,
    ) {
        let event =
            Event::AgentStandaloneCompactionStarted(tau_proto::AgentStandaloneCompactionStarted {
                agent_id: failed.agent_id.clone(),
                transaction_id: plan.transaction_id,
                compact_prompt_id: plan.compact_prompt_id,
                cut: plan.cut,
                resume_through: plan.resume_through,
                model: plan.model,
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                originator: plan.originator,
                supersedes: Some(failed.transaction_id.clone()),
                trigger: tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                    failed_transaction_id: failed.transaction_id.clone(),
                    roll_through: plan.roll_through,
                },
            });
        self.publish_event_for_agent_with_completion(
            cid,
            None,
            event,
            Some(AgentPublishCompletion::RollingCompactionStart {
                owned_publication: None,
            }),
            false,
        );
    }

    /// Classify a standalone terminal before it changes any context or cache
    /// state, including the complete durable-boundary validation.
    pub(super) fn classify_standalone_compaction_terminal(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
    ) -> ProviderTerminalPlan {
        if response.error.is_some() || response.failure_kind.is_some() {
            if response.standalone_rejection_reason()
                == Some(tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable)
                && !self
                    .prompt_coordination
                    .prompt_runtime
                    .semantic_output
                    .contains(&response.agent_prompt_id)
            {
                return ProviderTerminalPlan::StandaloneCompaction(
                    StandaloneCompactionTerminalPlan::Rejected(
                        StandaloneCompactionRejection::LocalSummaryUnusable,
                    ),
                );
            }
            if response.failure_kind
                == Some(tau_proto::ProviderFailureKind::TransientCompactionExhausted)
                && response.stop_reason == ProviderStopReason::Error
                && response.output_items.is_empty()
                && !self
                    .prompt_coordination
                    .prompt_runtime
                    .semantic_output
                    .contains(&response.agent_prompt_id)
            {
                return ProviderTerminalPlan::StandaloneCompaction(
                    StandaloneCompactionTerminalPlan::Rejected(
                        StandaloneCompactionRejection::TransientCompactionExhausted,
                    ),
                );
            }
            if response
                .failure_kind
                .is_some_and(tau_proto::ProviderFailureKind::is_capacity_rejection)
                && response.stop_reason == ProviderStopReason::Error
                && response.output_items.is_empty()
                && !self
                    .prompt_coordination
                    .prompt_runtime
                    .semantic_output
                    .contains(&response.agent_prompt_id)
            {
                return ProviderTerminalPlan::StandaloneCompaction(
                    StandaloneCompactionTerminalPlan::Rejected(
                        if response.failure_kind
                            == Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
                        {
                            StandaloneCompactionRejection::ContextWindowExceeded
                        } else {
                            StandaloneCompactionRejection::MessageTooLarge
                        },
                    ),
                );
            }
            return ProviderTerminalPlan::StandaloneCompaction(
                StandaloneCompactionTerminalPlan::Rejected(
                    StandaloneCompactionRejection::ProviderError,
                ),
            );
        }
        if response.stop_reason == ProviderStopReason::Length
            && response.backend.as_ref().is_some_and(|backend| {
                matches!(
                    backend.kind,
                    tau_proto::ProviderBackendKind::PublicResponses
                        | tau_proto::ProviderBackendKind::ChatCompletions
                )
            })
        {
            return ProviderTerminalPlan::StandaloneCompaction(
                StandaloneCompactionTerminalPlan::Rejected(
                    StandaloneCompactionRejection::OutputLengthExceeded,
                ),
            );
        }
        if response.stop_reason != ProviderStopReason::EndTurn {
            return ProviderTerminalPlan::StandaloneCompaction(
                StandaloneCompactionTerminalPlan::Rejected(
                    StandaloneCompactionRejection::InvalidStop,
                ),
            );
        }
        let replacement_window = match self.local_summary_compaction_window(&response.output_items)
        {
            Ok(Some(window)) => window,
            Ok(None) => {
                let Ok(window) =
                    tau_proto::ValidatedCompactionWindow::new(response.output_items.clone())
                else {
                    return ProviderTerminalPlan::StandaloneCompaction(
                        StandaloneCompactionTerminalPlan::Rejected(
                            StandaloneCompactionRejection::InvalidWindow,
                        ),
                    );
                };
                window
            }
            Err(()) => {
                return ProviderTerminalPlan::StandaloneCompaction(
                    StandaloneCompactionTerminalPlan::Rejected(
                        StandaloneCompactionRejection::InvalidWindow,
                    ),
                );
            }
        };
        if !self.standalone_compaction_boundary_is_valid(cid, response, &replacement_window) {
            return ProviderTerminalPlan::StandaloneCompaction(
                StandaloneCompactionTerminalPlan::Rejected(
                    StandaloneCompactionRejection::InvalidWindow,
                ),
            );
        }
        ProviderTerminalPlan::StandaloneCompaction(StandaloneCompactionTerminalPlan::Accepted(
            replacement_window,
        ))
    }

    /// Converts a local narrative into its exact synthetic user checkpoint.
    /// Other providers retain their exact output window unchanged.
    pub(super) fn local_summary_compaction_window(
        &self,
        output_items: &[ContextItem],
    ) -> Result<Option<tau_proto::ValidatedCompactionWindow>, ()> {
        compaction_supplement::compose(output_items)
    }

    /// Checks the complete core boundary contract without appending it.
    pub(super) fn standalone_compaction_boundary_is_valid(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        replacement_window: &tau_proto::ValidatedCompactionWindow,
    ) -> bool {
        let Some((agent_id, parent, boundary)) =
            self.standalone_compaction_boundary(cid, response, replacement_window)
        else {
            return false;
        };
        self.session_runtime
            .agent_store
            .validate_agent_event_at(
                &agent_id,
                None,
                parent,
                &boundary,
                tau_proto::UnixMicros::now(),
            )
            .is_ok()
    }

    /// Materializes the exact boundary that a validated standalone terminal
    /// would append at the current agent head.
    pub(super) fn standalone_compaction_boundary(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        replacement_window: &tau_proto::ValidatedCompactionWindow,
    ) -> Option<(String, tau_core::AgentEventParent, Event)> {
        let agent = self.agent_runtime.agent_registry.agents.get(cid)?;
        let (transaction_id, cut, model, compact_prompt_id) =
            match &agent.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::Running {
                    id,
                    cut,
                    model,
                    compact_prompt_id,
                    ..
                } => (id.clone(), *cut, model.clone(), compact_prompt_id.clone()),
                _ => return None,
            };
        let agent_id = agent.identity.agent_id.clone()?;
        let suffix_end = agent
            .identity
            .head
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        let parent = agent.identity.head.map_or(
            tau_core::AgentEventParent::Root,
            tau_core::AgentEventParent::Under,
        );
        Some((
            agent_id.to_string(),
            parent,
            Event::AgentCompacted(tau_proto::AgentCompacted {
                effectiveness: self.compaction_effectiveness(
                    cid,
                    response,
                    &response.agent_prompt_id,
                    cut,
                    suffix_end,
                    replacement_window.items(),
                ),
                compaction_input_bytes: response.compaction_input_bytes,
                original_input_tokens: response
                    .usage
                    .as_ref()
                    .map(|usage| tau_proto::TokenCount::new(usage.prompt_sent_tokens)),
                compaction_output_tokens: response
                    .usage
                    .as_ref()
                    .map(|usage| usage.response_received_tokens)
                    .map(tau_proto::TokenCount::new),
                compact_prompt_id,
                model,
                operation: tau_proto::PromptOperation::StandaloneCompaction,
                agent_id: response.agent_id.clone(),
                transaction_id,
                cut,
                suffix_end,
                replacement_window: replacement_window.items().to_vec(),
            }),
        ))
    }

    /// Reduce one standalone terminal at its existing multi-fact publication
    /// cut.
    pub(super) fn reduce_standalone_compaction_terminal(
        &mut self,
        terminal: EagerStandaloneCompactionTerminal<'_>,
    ) {
        let EagerStandaloneCompactionTerminal {
            cid,
            plan,
            response,
            source,
        } = terminal;
        match plan {
            prepared_standalone_terminal::PreparedStandaloneTerminal::Accepted(boundary) => {
                self.accept_standalone_compaction(cid, response, boundary, source);
            }
            prepared_standalone_terminal::PreparedStandaloneTerminal::Rejected {
                reason,
                failure,
            } => {
                self.reject_prepared_standalone_compaction(
                    cid,
                    response,
                    reason,
                    failure.map(|failure| *failure),
                    source,
                );
            }
        }
    }

    /// Derive the existing typed standalone failure after its canonical
    /// provider context rejection commits.
    pub(super) fn reduce_committed_standalone_context_rejection(
        &mut self,
        cid: &AgentId,
        reducer: CommittedStandaloneContextRejection,
    ) {
        let CommittedStandaloneContextRejection {
            response,
            source,
            yield_before_retreat,
        } = reducer;
        if yield_before_retreat {
            let _ = self.runtime_io.tx.send(HarnessEvent::Command(
                HarnessCommand::ResumeLocalCapacityRetreat {
                    cid: cid.clone(),
                    incarnation: self.agent_runtime.agent_registry.agents[cid]
                        .identity
                        .runtime_incarnation,
                    prompt_id: response.agent_prompt_id.clone(),
                },
            ));
            return;
        }
        self.fail_standalone_compaction(
            cid,
            &response,
            response
                .standalone_rejection_reason()
                .expect("classified standalone rejection committed"),
            source.as_ref(),
        );
    }

    pub(super) fn accept_standalone_compaction(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        prepared_boundary: Option<(tau_core::AgentEventParent, Box<Event>)>,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let Some((parent, boundary)) = prepared_boundary else {
            self.emit_info("ignoring standalone compaction response without an active transaction");
            return;
        };
        if !self.standalone_compaction_response_matches_current_branch(cid, response) {
            self.fail_standalone_compaction(
                cid,
                response,
                tau_proto::StandaloneCompactionFailureReason::StaleBranch,
                source,
            );
            return;
        }
        let retains_reactive_recovery = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| match &agent.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::Running { id, .. } => {
                    self.reactive_compaction_watch_owner(cid, id)
                }
                _ => None,
            })
            .is_some();
        if !retains_reactive_recovery {
            self.settle_standalone_provider_watch_status(cid, response);
        }
        self.publish_event_for_agent_with_completion(
            cid,
            source,
            *boundary,
            Some(AgentPublishCompletion::OwedCompactionFact {
                batch_parent: match parent {
                    tau_core::AgentEventParent::Root => tau_proto::AgentHead::Root,
                    tau_core::AgentEventParent::Under(node) => tau_proto::AgentHead::Node(node),
                    tau_core::AgentEventParent::InheritHead => {
                        unreachable!("standalone boundary always captures an explicit parent")
                    }
                },
                finished_prompt_to_clear: Some(response.agent_prompt_id.clone()),
                owned_publication: None,
            }),
            false,
        );
    }

    pub(super) fn standalone_compaction_response_matches_current_branch(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
    ) -> bool {
        let Some((resume_through, model, branch_generation, compact_prompt_id)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| match &agent.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::Running {
                    resume_through,
                    model,
                    branch_generation,
                    active_attempt_id: compact_prompt_id,
                    ..
                } => Some((
                    *resume_through,
                    model,
                    *branch_generation,
                    compact_prompt_id,
                )),
                _ => None,
            })
        else {
            return false;
        };
        if compact_prompt_id != &response.agent_prompt_id {
            return false;
        }
        let suffix_head = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.head);
        let branch_matches = resume_through.is_none_or(|resume| {
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.as_deref())
                .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
                .is_some_and(|tree| {
                    tree.is_ancestor_head(
                        resume,
                        suffix_head.map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node),
                    )
                })
        });
        let operation_matches = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| self.model_for_agent_role(agent))
            .is_some_and(|prompt_model| prompt_model == *model);
        let branch_generation_matches = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.identity.branch_generation == branch_generation);
        branch_matches && branch_generation_matches && operation_matches
    }

    pub(super) fn reject_standalone_compaction(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        rejection: StandaloneCompactionRejection,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let failure = (!matches!(
            rejection,
            StandaloneCompactionRejection::ContextWindowExceeded
                | StandaloneCompactionRejection::MessageTooLarge
                | StandaloneCompactionRejection::LocalSummaryUnusable
        ))
        .then(|| self.prepare_standalone_failure(cid, response, rejection.durable_reason()))
        .flatten();
        self.reject_prepared_standalone_compaction(cid, response, rejection, failure, source);
    }

    /// Preserve rejection diagnostics and publication order while applying the
    /// exact outcome prepared before terminal accounting effects.
    fn reject_prepared_standalone_compaction(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        rejection: StandaloneCompactionRejection,
        failure: Option<prepared_standalone_failure::PreparedStandaloneFailure>,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        match rejection {
            StandaloneCompactionRejection::ProviderError
            | StandaloneCompactionRejection::LocalSummaryUnusable
            | StandaloneCompactionRejection::TransientCompactionExhausted => self.emit_info(&format!(
                "provider failed standalone compaction for agent_prompt_id={}",
                response.agent_prompt_id
            )),
            StandaloneCompactionRejection::ContextWindowExceeded
            | StandaloneCompactionRejection::MessageTooLarge => self.emit_info(&format!(
                "provider context-rejected standalone compaction for agent_prompt_id={}",
                response.agent_prompt_id
            )),
            StandaloneCompactionRejection::InvalidStop => self.emit_info(&format!(
                "provider returned a non-terminal standalone compaction stop for agent_prompt_id={}",
                response.agent_prompt_id
            )),
            StandaloneCompactionRejection::OutputLengthExceeded => self.emit_info(&format!(
                "provider exhausted standalone compaction output for agent_prompt_id={}",
                response.agent_prompt_id
            )),
            StandaloneCompactionRejection::InvalidWindow => self.emit_info(&format!(
                "provider returned an invalid standalone compaction window for agent_prompt_id={}",
                response.agent_prompt_id
            )),
        }
        if matches!(
            rejection,
            StandaloneCompactionRejection::ContextWindowExceeded
                | StandaloneCompactionRejection::MessageTooLarge
                | StandaloneCompactionRejection::LocalSummaryUnusable
        ) {
            let retained_response = self.clone_finished_response_for_timing(
                provider_terminal_timing::ProviderTerminalStage::RetainedPlanClone,
                response,
            );
            self.enqueue_finished_response_for_timing(
                cid,
                source,
                response,
                Some(AgentPublishCompletion::StandaloneContextRejection {
                    reducer: CommittedStandaloneContextRejection {
                        yield_before_retreat: false,
                        response: Box::new(retained_response),
                        source: source.cloned(),
                    },
                    owned_publication: None,
                }),
                false,
            );
            return;
        }
        if let Some(failure) = failure {
            self.apply_standalone_failure(cid, response, failure, source);
        }
    }

    pub(super) fn fail_standalone_compaction(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        reason: tau_proto::StandaloneCompactionFailureReason,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        if let Some(prepared) = self.prepare_standalone_failure(cid, response, reason) {
            self.apply_standalone_failure(cid, response, prepared, source);
        }
    }

    /// Build the exact standalone failure without consuming continuation
    /// identities, clearing snapshots, or publishing watcher changes.
    pub(super) fn prepare_standalone_failure(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        reason: tau_proto::StandaloneCompactionFailureReason,
    ) -> Option<prepared_standalone_failure::PreparedStandaloneFailure> {
        let transaction = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| match &agent.dispatch.activation_dispatch {
                path_crate_agent::ActivationDispatchState::Running {
                    id,
                    cut,
                    resume_through,
                    active_attempt_id: compact_prompt_id,
                    ..
                } if compact_prompt_id == &response.agent_prompt_id => {
                    Some((id.clone(), *cut, *resume_through))
                }
                _ => None,
            });
        let (transaction_id, cut, resume_through) = transaction?;
        let context_irreducible = self
            .previous_useful_compaction_cut(
                response.agent_id.as_str(),
                self.selected_head_for_agent(cid).unwrap_or(cut),
                cut,
            )
            .is_none();
        let permits_retreat = reason.is_capacity_rejection()
            || (reason == tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable
                && self
                    .session_runtime
                    .agent_store
                    .agent(response.agent_id.as_str())
                    .is_some_and(|tree| tree.local_summary_unusable_can_retreat(&transaction_id)));
        let retreat_plan = if permits_retreat {
            let agent_id = response.agent_id.as_str();
            let started = self
                .session_runtime
                .agent_store
                .agent(agent_id)
                .and_then(|tree| match tree.standalone_compaction_recovery() {
                    Some(tau_core::StandaloneCompactionRecovery::Interrupted(started))
                    | Some(tau_core::StandaloneCompactionRecovery::RejectedAwaitingFailure {
                        started,
                        ..
                    }) if started.transaction_id == transaction_id => Some(started),
                    _ => None,
                });
            started.and_then(|started| {
                    let active_head = self.selected_head_for_agent(cid).unwrap_or(started.cut);
                    let predecessor =
                        self.previous_useful_compaction_cut(agent_id, active_head, started.cut)?;
                    let next = self
                        .agent_runtime
                        .agent_registry
                        .agents
                        .get(cid)?
                        .dispatch
                        .next_prompt_index;
                    let transaction_id =
                        tau_proto::CompactionTransactionId::parse(format!("ct-{next}")).ok()?;
                    let compact_prompt_id =
                        tau_proto::AgentPromptId::parse(format!("ap-{agent_id}-{next}")).ok()?;
                    Some(tau_proto::ContextRetreatPlan {
                        transaction_id,
                        compact_prompt_id,
                        cut: predecessor,
                        roll_through: match &started.trigger {
                            tau_proto::StandaloneCompactionTrigger::AutomaticThresholdEvidence {
                                ..
                            }
                            | tau_proto::StandaloneCompactionTrigger::AutomaticPolicy { .. } => {
                                started.cut
                            }
                            tau_proto::StandaloneCompactionTrigger::AutomaticContextRetreat {
                                roll_through,
                                ..
                            } => *roll_through,
                            tau_proto::StandaloneCompactionTrigger::AutomaticOutputLengthContinuation { .. } => {
                                match self.session_runtime.agent_store.agent(agent_id)?
                                    .reactive_compaction_progress(&started.transaction_id)
                                {
                                    Some(tau_core::ReactiveCompactionProgress::NeedsContinuation { target_cut }) => target_cut,
                                    _ => started.cut,
                                }
                            }
                            tau_proto::StandaloneCompactionTrigger::ReactiveContextOverflow {
                                failed_agent_prompt_id,
                            } => self
                                .session_runtime
                                .agent_store
                                .agent(agent_id)?
                                .reactive_compaction_target(failed_agent_prompt_id)?,
                            _ => started.cut,
                        },
                        model: started.model,
                        originator: started.originator,
                        resume_through: started.resume_through,
                    })
                })
        } else {
            None
        };
        let output_length_continuation =
            if reason == tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded {
                self.prepare_local_summary_continuation(cid, response)
            } else {
                None
            };
        let batch_parent = self
            .selected_head_for_agent(cid)
            .unwrap_or(tau_proto::AgentHead::Root);
        let final_reason =
            if reason.is_capacity_rejection() && retreat_plan.is_none() && context_irreducible {
                tau_proto::StandaloneCompactionFailureReason::ContextIrreducible
            } else {
                reason
            };
        Some(prepared_standalone_failure::PreparedStandaloneFailure {
            failed: tau_proto::AgentStandaloneCompactionFailed {
                agent_id: response.agent_id.clone(),
                transaction_id,
                cut,
                reason: final_reason,
                resume_through,
                context_retreat: retreat_plan,
                output_length_continuation,
                incomplete_response: response
                    .backend
                    .as_ref()
                    .filter(|backend| {
                        final_reason
                            == tau_proto::StandaloneCompactionFailureReason::OutputLengthExceeded
                            && response.stop_reason == ProviderStopReason::Length
                            && matches!(
                                backend.kind,
                                tau_proto::ProviderBackendKind::PublicResponses
                                    | tau_proto::ProviderBackendKind::ChatCompletions
                            )
                    })
                    .cloned()
                    .map(|backend| {
                        Box::new(tau_proto::StandaloneCompactionIncomplete {
                            agent_prompt_id: response.agent_prompt_id.clone(),
                            output_items: response.output_items.clone(),
                            usage: response.usage.clone(),
                            provider_response_id: response.provider_response_id.clone(),
                            provider_attempt: response.provider_attempt,
                            backend,
                        })
                    }),
            },
            batch_parent,
            diagnostic_reason: reason,
        })
    }

    /// Apply an admitted standalone failure at the original cleanup/publication
    /// cut. Its successor, if any, still waits for the failure fact to commit.
    pub(super) fn apply_standalone_failure(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        prepared: prepared_standalone_failure::PreparedStandaloneFailure,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let prepared_standalone_failure::PreparedStandaloneFailure {
            failed,
            batch_parent,
            diagnostic_reason: reason,
        } = prepared;
        let has_successor =
            failed.context_retreat.is_some() || failed.output_length_continuation.is_some();
        if has_successor && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
        {
            agent.dispatch.next_prompt_index = agent.dispatch.next_prompt_index.saturating_add(1);
        }
        // Rejection retains neither cache evidence nor context-recovery
        // authority, but it must release prompt-local dispatch snapshots.
        self.provider_runtime
            .cache_residency
            .drop_prompt(&response.agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .context_size_alerts
            .remove(&response.agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .compaction_policies
            .remove(&response.agent_prompt_id);
        self.clear_finished_response_prompt_route(&response.agent_prompt_id);
        self.clear_prompt_tool_snapshot(&response.agent_prompt_id);
        if !has_successor {
            self.settle_standalone_provider_watch_status(cid, response);
            let detail = match reason {
                tau_proto::StandaloneCompactionFailureReason::ProviderError => response
                    .error_category
                    .unwrap_or(tau_proto::ProviderErrorCategory::Unknown)
                    .description(),
                _ => reason.description(),
            };
            let recovery = if matches!(
                reason,
                tau_proto::StandaloneCompactionFailureReason::TransientCompactionExhausted
                    | tau_proto::StandaloneCompactionFailureReason::LocalSummaryUnusable
            ) {
                "inference is paused; recover explicitly with :compact or authorized agent_compact"
            } else {
                "retry with :compact, switch model/role, or rewind"
            };
            self.emit_info_important(&format!(
                "standalone compaction failed for agent `{cid}` ({reason:?}): {detail}; {recovery}"
            ));
        }
        self.publish_event_for_agent_with_completion(
            cid,
            source,
            Event::AgentStandaloneCompactionFailed(failed),
            Some(AgentPublishCompletion::OwedCompactionFact {
                batch_parent,
                finished_prompt_to_clear: None,
                owned_publication: None,
            }),
            false,
        );
    }

    /// Replace or retire the current provider-watch snapshot when one
    /// standalone provider prompt reaches a terminal response.
    fn settle_standalone_provider_watch_status(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
    ) {
        let Some(public_id) = self.ensure_agent_id_for_agent(cid) else {
            return;
        };
        if self
            .prompt_coordination
            .compaction_runtime
            .silent_failure_prompts
            .contains(&response.agent_prompt_id)
            || response
                .output_items
                .iter()
                .any(|item| matches!(item, ContextItem::ToolCall(_)))
        {
            self.agent_runtime
                .agent_watch
                .provider_status
                .remove(public_id.as_str());
            return;
        }
        let failure_kind = provider_watch_failure_kind(response);
        let lifecycle_notification_only = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.turn.lifecycle_notification_only_turn);
        if let Some(failure_kind) = failure_kind
            && !lifecycle_notification_only
        {
            let turn_generation = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .map_or(tau_proto::AgentOuterTurnGeneration::initial(), |agent| {
                    agent.turn.turn_generation
                });
            self.update_agent_watch_provider_status(
                &public_id,
                tau_proto::AgentWatchProviderStatusNotification {
                    session_id: self.session_runtime.current_session_id.clone(),
                    subscription_id: String::new(),
                    turn_generation,
                    agent_prompt_id: response.agent_prompt_id.clone(),
                    state: tau_proto::AgentWatchProviderState::TerminalError {
                        failure_kind,
                        attempt: response.provider_attempt.get(),
                    },
                    initial: false,
                },
            );
            return;
        }
        self.agent_runtime
            .agent_watch
            .provider_status
            .remove(public_id.as_str());
    }

    pub(super) fn clear_malformed_repetition_output(
        &mut self,
        response: &mut ProviderResponseFinished,
    ) {
        if response.stop_reason == ProviderStopReason::RepetitionDetected
            && !response.output_items.is_empty()
        {
            self.emit_info(&format!(
                "provider response {} used repetition_detected with output items; clearing malformed output",
                response.agent_prompt_id
            ));
            response.output_items.clear();
        }
    }

    pub(super) fn discard_finished_response_if_canceled(
        &mut self,
        agent_prompt_id: &AgentPromptId,
    ) -> bool {
        if self
            .prompt_coordination
            .canceled_prompts
            .remove(agent_prompt_id)
        {
            self.discard_finished_response_prompt_tracking(agent_prompt_id);
            return true;
        }
        false
    }

    pub(super) fn discard_finished_response_prompt_tracking(
        &mut self,
        agent_prompt_id: &AgentPromptId,
    ) {
        self.release_provider_attempt_tracking(agent_prompt_id);
        self.prompt_coordination
            .compaction_runtime
            .images
            .remove(agent_prompt_id);
        self.provider_runtime
            .cache_residency
            .drop_prompt(agent_prompt_id);
        self.remember_ephemeral_provider_prompt(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .context_limits
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .context_size_alerts
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .compaction_policies
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .agents
            .remove(agent_prompt_id.as_str());
        self.provider_runtime
            .pending_prompts
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .models
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .estimated_cost_rates
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .semantic_output
            .remove(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .operations
            .remove(agent_prompt_id);
        self.clear_prompt_tool_snapshot(agent_prompt_id);
    }

    /// Terminalize a live ordinary prompt whose tool-bearing response cannot
    /// acquire the AgentTree's sole foreground round.
    pub(super) fn terminalize_global_round_rejected_prompt(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let marked_owner = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .and_then(|tree| tree.marked_inference_through(&response.agent_prompt_id))
            .is_some();
        if let Some((session_id, originator)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|agent| {
                (
                    agent.identity.session_id.clone(),
                    agent.identity.originator.clone(),
                )
            })
        {
            if marked_owner {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_stale_provider_responses
                    .insert(
                        response.agent_prompt_id.clone(),
                        PendingStaleProviderResponse {
                            response: response.clone(),
                        },
                    );
            }
            self.publish_prompt_terminated_from(
                session_id,
                response.agent_prompt_id.clone(),
                AgentPromptTerminationReason::Canceled,
                originator,
                None,
                source,
            );
        }
        if marked_owner {
            return;
        }
        self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            if agent.dispatch.in_flight_prompt.as_ref() == Some(&response.agent_prompt_id) {
                agent.dispatch.in_flight_prompt = None;
            }
            if agent.dispatch.last_prompt_id.as_ref() == Some(&response.agent_prompt_id) {
                agent.dispatch.last_prompt_id = None;
            }
            if matches!(
                &agent.dispatch.activation_dispatch,
                crate::agent::ActivationDispatchState::DispatchUncertain {
                    agent_prompt_id,
                    ..
                } if agent_prompt_id == &response.agent_prompt_id
            ) {
                agent.dispatch.activation_dispatch =
                    path_crate_agent::ActivationDispatchState::None;
            }
        }
        self.set_agent_turn_state(cid, AgentTurnState::Idle);
        self.try_advance_queue();
    }

    pub(super) fn clear_finished_response_prompt_route(&mut self, agent_prompt_id: &AgentPromptId) {
        self.release_provider_attempt_tracking(agent_prompt_id);
        self.remember_ephemeral_provider_prompt(agent_prompt_id);
        self.prompt_coordination
            .prompt_runtime
            .agents
            .remove(agent_prompt_id.as_str());
        self.provider_runtime
            .pending_prompts
            .remove(agent_prompt_id);
    }

    pub(super) fn remember_ephemeral_provider_prompt(&mut self, agent_prompt_id: &AgentPromptId) {
        if self
            .prompt_coordination
            .prompt_runtime
            .agents
            .get(agent_prompt_id)
            .and_then(|cid| self.agent_runtime.agent_registry.agents.get(cid))
            .is_some_and(|agent| agent.identity.persistence.is_ephemeral())
        {
            self.prompt_coordination
                .prompt_runtime
                .ephemeral_provider_prompts
                .insert(agent_prompt_id.clone());
        }
    }

    /// Preserve debug-suppression classification before an ephemeral runtime
    /// owner disappears while provider prompts remain correlated.
    pub(super) fn tombstone_ephemeral_provider_prompts_for_agent(&mut self, cid: &AgentId) {
        if !self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.identity.persistence.is_ephemeral())
        {
            return;
        }
        self.prompt_coordination
            .prompt_runtime
            .ephemeral_provider_prompts
            .extend(
                self.prompt_coordination
                    .prompt_runtime
                    .agents
                    .iter()
                    .filter_map(|(prompt_id, owner)| (owner == cid).then_some(prompt_id.clone())),
            );
    }

    pub(super) fn update_finished_response_context_usage(
        &mut self,
        response_cid: Option<&AgentId>,
        agent_prompt_id: &AgentPromptId,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        // Per-conversation usage: separate from the global tracker because side
        // agents shouldn't clobber the user's status bar, but generic agent
        // stats still need their context usage.
        if let Some(cid) = response_cid {
            let usage_model = self
                .prompt_coordination
                .prompt_runtime
                .models
                .get(agent_prompt_id)
                .cloned();
            self.update_agent_context_usage(
                cid,
                Some(agent_prompt_id),
                usage_model.as_ref(),
                input_tokens,
                cached_tokens,
                source,
            );
        }
    }

    /// Queue each enabled named context-size alert once while usage remains
    /// above its threshold. Alerts ride the current tool round or dispatch
    /// after the finished turn through the ordinary internal-prompt queue.
    #[cfg(test)]
    pub(super) fn queue_crossed_context_size_alerts(
        &mut self,
        cid: &AgentId,
        input_tokens: Option<u64>,
        alerts: &BTreeMap<String, tau_config::settings::ContextSizeAlert>,
    ) {
        let prompt_id =
            tau_proto::AgentPromptId::parse("ap-test-alert").expect("known-safe test prompt id");
        self.queue_crossed_context_size_alerts_for_prompt(cid, &prompt_id, input_tokens, alerts);
    }

    pub(super) fn queue_crossed_context_size_alerts_for_prompt(
        &mut self,
        cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
        input_tokens: Option<u64>,
        alerts: &BTreeMap<String, tau_config::settings::ContextSizeAlert>,
    ) {
        let Some(input_tokens) = input_tokens else {
            return;
        };
        let status_available = self
            .prompt_coordination
            .prompt_runtime
            .tool_specs
            .get(agent_prompt_id)
            .map_or_else(
                || {
                    self.agent_runtime
                        .agent_registry
                        .agents
                        .get(cid)
                        .is_some_and(|agent| agent.turn.terminal_status_was_available)
                },
                |_| {
                    self.prompt_coordination
                        .prompt_runtime
                        .trailer_prompts
                        .status
                        .contains(agent_prompt_id)
                },
            );
        let logical_status = self.agent_runtime.agent_registry.agents.get(cid).map_or(
            tau_proto::AgentWorkStatusPhase::Working,
            |agent| {
                if status_available {
                    agent.turn.work_status.phase()
                } else {
                    tau_proto::AgentWorkStatusPhase::Working
                }
            },
        );
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        agent.execution.fired_context_size_alerts.retain(|name| {
            alerts.get(name).is_some_and(|alert| {
                alert.enable
                    && matches!(
                        alert.when.at,
                        path_tau_config_settings::ContextPolicyPoint::AfterResponse
                            | path_tau_config_settings::ContextPolicyPoint::OuterTurnFinished
                    )
                    && alert
                        .threshold
                        .is_exceeded_by(tau_proto::TokenCount::new(input_tokens))
            })
        });
        for (name, alert) in alerts {
            if alert.enable
                && alert.when.at == path_tau_config_settings::ContextPolicyPoint::AfterResponse
                && alert
                    .when
                    .statuses
                    .as_ref()
                    .is_none_or(|statuses| statuses.contains(&logical_status))
                && alert
                    .threshold
                    .is_exceeded_by(tau_proto::TokenCount::new(input_tokens))
                && agent
                    .execution
                    .fired_context_size_alerts
                    .insert(name.clone())
            {
                agent
                    .dispatch
                    .pending_prompts
                    .push_back(PendingPrompt::context_size_alert(alert.message.clone()));
            }
        }
    }

    /// Queues successful-response notices whose lifecycle selector owns the
    /// just-committed outer-turn finish.
    pub(super) fn queue_outer_turn_finished_context_size_alerts(
        &mut self,
        cid: &AgentId,
        outer_turn_id: &tau_proto::AgentOuterTurnId,
    ) {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) else {
            return;
        };
        if !agent.turn.terminal_notice_eligible
            || agent.turn.terminal_outer_turn_id.as_ref() != Some(outer_turn_id)
        {
            return;
        }
        let alerts = std::mem::take(&mut agent.turn.terminal_context_size_alerts);
        agent.turn.terminal_notice_eligible = false;
        agent.turn.terminal_outer_turn_id = None;
        let Some(input_tokens) = agent.execution.context_input_tokens else {
            return;
        };
        let logical_status = if agent.turn.terminal_status_was_available {
            agent.turn.work_status.phase()
        } else {
            tau_proto::AgentWorkStatusPhase::Done
        };
        for (name, alert) in alerts {
            if alert.enable
                && alert.when.at == path_tau_config_settings::ContextPolicyPoint::OuterTurnFinished
                && alert
                    .when
                    .statuses
                    .as_ref()
                    .is_none_or(|statuses| statuses.contains(&logical_status))
                && alert.threshold.is_exceeded_by(input_tokens)
                && agent.execution.fired_context_size_alerts.insert(name)
            {
                agent
                    .dispatch
                    .pending_prompts
                    .push_back(PendingPrompt::context_size_alert(alert.message));
            }
        }
    }

    pub(super) fn emit_duplicate_finished_response_notice(
        &mut self,
        agent_prompt_id: &AgentPromptId,
    ) {
        if self.provider_prompt_targets_ephemeral(agent_prompt_id) {
            return;
        }
        // Dedupe: under at-least-once delivery the agent may resend a
        // finished-response after a reconnect. The first delivery
        // removed the entry from `prompt_agents`; later ones
        // must be ignored rather than falling back to another
        // session route, which would silently misroute the duplicate.
        self.emit_info(&format!(
            "discarding duplicate agent response for agent_prompt_id={agent_prompt_id}"
        ));
    }

    pub(super) fn assign_finished_response_agent_id(
        &mut self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
    ) -> bool {
        let Some(agent_id) = self.target_agent_id_for_agent(cid) else {
            if !self.provider_prompt_targets_ephemeral(&response.agent_prompt_id) {
                self.emit_info(&format!(
                    "discarding agent response after owner unload for agent_prompt_id={}",
                    response.agent_prompt_id
                ));
            }
            self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
            return false;
        };
        response.agent_id = agent_id;
        true
    }

    pub(super) fn discard_finished_response_if_stale(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        source: Option<&tau_proto::ConnectionId>,
    ) -> bool {
        if !self.is_finished_response_stale(cid, &response.agent_prompt_id) {
            return false;
        }
        let marked_owner = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .and_then(|tree| tree.marked_inference_through(&response.agent_prompt_id))
            .is_some();
        if let Some((session_id, originator)) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|conv| {
                (
                    conv.identity.session_id.clone(),
                    conv.identity.originator.clone(),
                )
            })
        {
            if marked_owner {
                self.prompt_coordination
                    .prompt_runtime
                    .pending_stale_provider_responses
                    .insert(
                        response.agent_prompt_id.clone(),
                        PendingStaleProviderResponse {
                            response: response.clone(),
                        },
                    );
            }
            self.publish_prompt_terminated_from(
                session_id,
                response.agent_prompt_id.clone(),
                AgentPromptTerminationReason::Stale,
                originator,
                None,
                source,
            );
        }
        self.emit_info(&format!(
            "discarding stale agent response for agent_prompt_id={}",
            response.agent_prompt_id
        ));
        if !marked_owner {
            self.discard_finished_response_prompt_tracking(&response.agent_prompt_id);
        }
        true
    }

    pub(super) fn is_finished_response_stale(
        &self,
        cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
    ) -> bool {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|conv| {
                conv.dispatch
                    .last_prompt_id
                    .as_ref()
                    .is_some_and(|last| last != agent_prompt_id)
                    || conv
                        .dispatch
                        .in_flight_prompt
                        .as_ref()
                        .is_some_and(|in_flight| in_flight != agent_prompt_id)
            })
    }

    #[cfg(test)]
    pub(super) fn attach_finished_response_usage(
        &mut self,
        response: &mut ProviderResponseFinished,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        output_tokens: Option<u64>,
        update_live_totals: bool,
    ) {
        let prepared = self.prepare_finished_response_usage(
            response,
            input_tokens,
            cached_tokens,
            output_tokens,
        );
        let reported_cache_read_ceiling = response
            .usage
            .as_ref()
            .and_then(|usage| usage.prompt_cache_read_ceiling_tokens);
        let usage_prepared = prepared.is_some();
        if let Some(usage) = prepared {
            response.usage = Some(usage);
        }
        self.apply_finished_response_usage(
            response,
            usage_prepared,
            reported_cache_read_ceiling,
            update_live_totals,
        );
    }

    /// Apply the prepared usage at the original accounting effect boundary.
    pub(super) fn apply_finished_response_usage(
        &mut self,
        response: &ProviderResponseFinished,
        usage_prepared: bool,
        reported_cache_read_ceiling: Option<u64>,
        update_live_totals: bool,
    ) {
        // Preparation uses the captured dispatch model, not a possibly changed
        // selection. Only application consumes that prompt-local snapshot.
        self.prompt_coordination
            .prompt_runtime
            .models
            .remove(&response.agent_prompt_id);
        if usage_prepared {
            let usage = response.usage.as_ref().expect("prepared usage is attached");
            if let Some(rejected_ceiling) = reported_cache_read_ceiling
                && usage.prompt_cache_read_ceiling_tokens.is_none()
            {
                tracing::warn!(
                    target: "tau_harness",
                    agent_prompt_id = %response.agent_prompt_id,
                    prompt_sent_tokens = usage.prompt_sent_tokens,
                    prompt_cached_tokens = usage.prompt_cached_tokens,
                    prompt_cache_read_ceiling_tokens = rejected_ceiling,
                    "discarding invalid provider cache-read ceiling"
                );
            }
            if update_live_totals {
                let model = usage
                    .model
                    .as_ref()
                    .expect("prepared usage has its dispatch model");
                self.session_runtime
                    .current_session_state
                    .token_usage
                    .add_sent(model, usage.prompt_sent_tokens, usage.prompt_cached_tokens);
                self.session_runtime
                    .current_session_state
                    .token_usage
                    .add_received(model, usage.response_received_tokens);
            }
        }
    }

    /// Prepare response-local usage without consuming dispatch identity,
    /// changing totals, or emitting warnings.
    ///
    /// `None` means the existing attachment path must leave reported usage
    /// alone: no dispatch model or no observed counters were available.
    pub(super) fn prepare_finished_response_usage(
        &self,
        response: &ProviderResponseFinished,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        output_tokens: Option<u64>,
    ) -> Option<ProviderTokenUsage> {
        let model = self
            .prompt_coordination
            .prompt_runtime
            .models
            .get(&response.agent_prompt_id)?;
        if input_tokens.is_none() && cached_tokens.is_none() && output_tokens.is_none() {
            return None;
        }
        let sent_tokens = input_tokens.unwrap_or(0);
        let cached_tokens = cached_tokens.unwrap_or(0);
        let received_tokens = output_tokens.unwrap_or(0);
        let cache = response
            .usage
            .as_ref()
            .and_then(|usage| usage.cache.as_deref())
            .map(|cache| {
                let mut cache = *cache;
                cache.read_tokens = Some(cache.read_tokens.unwrap_or(cached_tokens));
                Box::new(cache)
            });
        let cached_tokens = cache
            .as_deref()
            .and_then(|cache| cache.read_tokens)
            .unwrap_or(cached_tokens);
        let cache_read_ceiling = validate_cache_read_ceiling(
            sent_tokens,
            cached_tokens,
            response
                .usage
                .as_ref()
                .and_then(|usage| usage.prompt_cache_read_ceiling_tokens),
        );
        Some(ProviderTokenUsage {
            model: Some(model.clone()),
            prompt_sent_tokens: sent_tokens,
            prompt_cached_tokens: cached_tokens,
            prompt_cache_read_ceiling_tokens: cache_read_ceiling,
            cache,
            response_received_tokens: received_tokens,
        })
    }

    #[cfg(test)]
    pub(super) fn add_finished_response_estimated_cost(
        &mut self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        source: Option<&tau_proto::ConnectionId>,
        update_live_totals: bool,
    ) {
        let prepared = self.prepare_finished_response_estimated_cost(response);
        response.estimated_api_cost_rates = prepared.as_ref().map(|cost| cost.rates);
        response.estimated_api_cost_increment = prepared.as_ref().map(|cost| cost.increment);
        self.apply_finished_response_estimated_cost(
            cid,
            response,
            source,
            update_live_totals,
            prepared,
        );
    }

    /// Apply prepared pricing without rebuilding or changing canonical fields.
    pub(super) fn apply_finished_response_estimated_cost(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        source: Option<&tau_proto::ConnectionId>,
        update_live_totals: bool,
        prepared: Option<prepared_provider_cost::PreparedProviderCost>,
    ) {
        self.prompt_coordination
            .prompt_runtime
            .estimated_cost_rates
            .remove(&response.agent_prompt_id);
        let Some(prepared) = prepared else {
            self.emit_agent_stats_updated_from(cid, source);
            return;
        };
        if prepared.used_fallback {
            tracing::warn!(
                target: "tau_harness",
                agent_prompt_id = %response.agent_prompt_id,
                model = ?response.usage.as_ref().and_then(|usage| usage.model.as_ref()),
                "accepted provider response has no dispatch pricing snapshot; \
                 using estimated API cost fallback"
            );
        }
        if update_live_totals {
            self.add_estimated_cost_increment(cid, prepared.increment, source);
        }
    }

    /// Publish the request-counting unknown observation before an independent
    /// post-dispatch cancellation outcome.
    pub(super) fn publish_awaiting_cancelled_standalone_accounting(
        &mut self,
        agent_prompt_id: &AgentPromptId,
    ) {
        let Some(owner) = self
            .prompt_coordination
            .standalone_accounting
            .owners
            .get(agent_prompt_id)
            .cloned()
        else {
            return;
        };
        let attempt = self
            .prompt_coordination
            .standalone_accounting
            .highest_retry_attempt
            .get(agent_prompt_id)
            .copied()
            .unwrap_or_default()
            .checked_add(1)
            .expect("retry authority reserves the final representable terminal");
        let logical_attempt =
            tau_proto::ProviderAttempt::new(attempt).expect("bounded attempt is nonzero");
        let identity = (agent_prompt_id.clone(), logical_attempt);
        if !self
            .prompt_coordination
            .standalone_accounting
            .observed_attempts
            .insert(identity.clone())
        {
            return;
        }
        self.prompt_coordination
            .standalone_accounting
            .awaiting_corrections
            .insert(agent_prompt_id.clone(), logical_attempt);
        self.publish_event_for_agent_with_completion(
            &owner.cid,
            Some(crate::harness::harness_connection_id()),
            Event::ProviderStandaloneExecutionAccounted(
                tau_proto::ProviderStandaloneExecutionAccounted {
                    session_id: owner.session_id,
                    agent_id: owner.agent_id,
                    agent_prompt_id: agent_prompt_id.clone(),
                    logical_attempt,
                    transaction_id: owner.transaction_id,
                    model: owner.model,
                    backend: None,
                    usage: tau_proto::StandaloneExecutionUsage::Unknown,
                    estimated_api_cost_rates: Some(owner.estimated_cost_rates),
                    estimated_api_cost_increment: None,
                    output: tau_proto::StandaloneExecutionOutput::Rejected,
                    finality:
                        tau_proto::StandaloneExecutionAccountingFinality::AwaitingCancelledTerminal,
                },
            ),
            Some(AgentPublishCompletion::StandaloneExecutionAccounting {
                key: (
                    identity.0,
                    identity.1,
                    StandaloneAccountingPublicationPhase::Initial,
                ),
                owned_publication: None,
            }),
            false,
        );
    }

    /// Close a dispatched attempt as final Unknown when its provider generation
    /// can no longer supply a correction.
    pub(super) fn publish_final_unknown_standalone_accounting(
        &mut self,
        agent_prompt_id: &AgentPromptId,
    ) {
        let Some(owner) = self
            .prompt_coordination
            .standalone_accounting
            .owners
            .get(agent_prompt_id)
            .cloned()
        else {
            return;
        };
        if let Some(logical_attempt) = self
            .prompt_coordination
            .standalone_accounting
            .awaiting_corrections
            .remove(agent_prompt_id)
        {
            let identity = (agent_prompt_id.clone(), logical_attempt);
            if !self
                .prompt_coordination
                .standalone_accounting
                .observed_corrections
                .insert(identity.clone())
            {
                return;
            }
            let corrected = tau_proto::ProviderStandaloneExecutionAccountingCorrected {
                session_id: owner.session_id.clone(),
                agent_id: owner.agent_id.clone(),
                agent_prompt_id: agent_prompt_id.clone(),
                logical_attempt,
                transaction_id: owner.transaction_id.clone(),
                model: owner.model.clone(),
                backend: None,
                usage: tau_proto::StandaloneExecutionUsage::Unknown,
                estimated_api_cost_rates: Some(owner.estimated_cost_rates),
                estimated_api_cost_increment: None,
                output: tau_proto::StandaloneExecutionOutput::Rejected,
            };
            self.prompt_coordination
                .standalone_accounting
                .owners
                .remove(agent_prompt_id);
            if self
                .prompt_coordination
                .standalone_accounting
                .folded
                .get(&identity)
                == Some(&FoldedStandaloneAccountingPhase::AwaitingCorrection)
            {
                self.publish_standalone_execution_accounting_correction_event(
                    &owner.cid, corrected,
                );
            } else {
                self.prompt_coordination
                    .standalone_accounting
                    .pending_corrections
                    .insert(
                        identity,
                        PendingStandaloneAccountingCorrection {
                            cid: owner.cid,
                            corrected,
                        },
                    );
            }
            return;
        }
        let attempt = self
            .prompt_coordination
            .standalone_accounting
            .highest_retry_attempt
            .get(agent_prompt_id)
            .copied()
            .unwrap_or_default()
            .checked_add(1)
            .expect("retry authority reserves the final representable terminal");
        let logical_attempt =
            tau_proto::ProviderAttempt::new(attempt).expect("bounded attempt is nonzero");
        let identity = (agent_prompt_id.clone(), logical_attempt);
        if !self
            .prompt_coordination
            .standalone_accounting
            .observed_attempts
            .insert(identity.clone())
        {
            return;
        }
        self.prompt_coordination
            .standalone_accounting
            .owners
            .remove(agent_prompt_id);
        self.publish_event_for_agent_with_completion(
            &owner.cid,
            Some(crate::harness::harness_connection_id()),
            Event::ProviderStandaloneExecutionAccounted(
                tau_proto::ProviderStandaloneExecutionAccounted {
                    session_id: owner.session_id,
                    agent_id: owner.agent_id,
                    agent_prompt_id: agent_prompt_id.clone(),
                    logical_attempt,
                    transaction_id: owner.transaction_id,
                    model: owner.model,
                    backend: None,
                    usage: tau_proto::StandaloneExecutionUsage::Unknown,
                    estimated_api_cost_rates: Some(owner.estimated_cost_rates),
                    estimated_api_cost_increment: None,
                    output: tau_proto::StandaloneExecutionOutput::Rejected,
                    finality: tau_proto::StandaloneExecutionAccountingFinality::Final,
                },
            ),
            Some(AgentPublishCompletion::StandaloneExecutionAccounting {
                key: (
                    identity.0,
                    identity.1,
                    StandaloneAccountingPublicationPhase::Initial,
                ),
                owned_publication: None,
            }),
            false,
        );
    }

    /// Publish a correction whose required initial observation already
    /// committed.
    pub(super) fn publish_standalone_execution_accounting_correction_event(
        &mut self,
        cid: &AgentId,
        corrected: tau_proto::ProviderStandaloneExecutionAccountingCorrected,
    ) {
        let key = (
            corrected.agent_prompt_id.clone(),
            corrected.logical_attempt,
            StandaloneAccountingPublicationPhase::Correction,
        );
        self.publish_event_for_agent_with_completion(
            cid,
            Some(crate::harness::harness_connection_id()),
            Event::ProviderStandaloneExecutionAccountingCorrected(corrected),
            Some(AgentPublishCompletion::StandaloneExecutionAccounting {
                key,
                owned_publication: None,
            }),
            false,
        );
    }

    /// Publish explicit unknown usage for a completed retry attempt.
    pub(super) fn publish_unknown_standalone_retry_accounting(
        &mut self,
        _cid: &AgentId,
        agent_prompt_id: &AgentPromptId,
        attempt: u32,
        _source: Option<&tau_proto::ConnectionId>,
    ) {
        let Some(owner) = self
            .prompt_coordination
            .standalone_accounting
            .owners
            .get(agent_prompt_id)
            .cloned()
        else {
            return;
        };
        if self
            .prompt_coordination
            .standalone_accounting
            .awaiting_corrections
            .contains_key(agent_prompt_id)
        {
            return;
        }
        let previous = self
            .prompt_coordination
            .standalone_accounting
            .highest_retry_attempt
            .get(agent_prompt_id)
            .copied()
            .unwrap_or_default();
        if attempt <= previous {
            return;
        }
        if previous.checked_add(1) != Some(attempt) || attempt == u32::MAX {
            if self
                .prompt_coordination
                .standalone_accounting
                .rejected_retry_bounds
                .insert(agent_prompt_id.clone())
            {
                tracing::warn!(
                    target: "tau_harness",
                    %agent_prompt_id,
                    attempt,
                    previous,
                    "standalone provider retry status is not a consecutive representable retry; retaining it only as transient provider diagnostics"
                );
            }
            return;
        }
        self.prompt_coordination
            .standalone_accounting
            .highest_retry_attempt
            .insert(agent_prompt_id.clone(), attempt);
        let logical_attempt =
            tau_proto::ProviderAttempt::new(attempt).expect("accepted retry is one-based");
        let identity = (agent_prompt_id.clone(), logical_attempt);
        if !self
            .prompt_coordination
            .standalone_accounting
            .observed_attempts
            .insert(identity.clone())
        {
            return;
        }
        let key = (
            identity.0.clone(),
            identity.1,
            StandaloneAccountingPublicationPhase::Initial,
        );
        self.publish_event_for_agent_with_completion(
            &owner.cid,
            Some(crate::harness::harness_connection_id()),
            Event::ProviderStandaloneExecutionAccounted(
                tau_proto::ProviderStandaloneExecutionAccounted {
                    session_id: owner.session_id.clone(),
                    agent_id: owner.agent_id.clone(),
                    agent_prompt_id: agent_prompt_id.clone(),
                    logical_attempt,
                    transaction_id: owner.transaction_id.clone(),
                    model: owner.model.clone(),
                    backend: None,
                    usage: tau_proto::StandaloneExecutionUsage::Unknown,
                    estimated_api_cost_rates: Some(owner.estimated_cost_rates),
                    estimated_api_cost_increment: None,
                    output: tau_proto::StandaloneExecutionOutput::Rejected,
                    finality: tau_proto::StandaloneExecutionAccountingFinality::Final,
                },
            ),
            Some(AgentPublishCompletion::StandaloneExecutionAccounting {
                key,
                owned_publication: None,
            }),
            false,
        );
    }

    /// Accounts for one accepted response increment and publishes affected live
    /// snapshots.
    pub(super) fn add_estimated_cost_increment(
        &mut self,
        cid: &AgentId,
        increment: tau_proto::EstimatedApiCost,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let changed_agents = self.agent_runtime.agent_registry.cost_ledger.add_increment(
            cid,
            increment,
            &self.agent_runtime.agent_registry.creator_topology,
        );
        for changed_agent_id in changed_agents {
            if self
                .agent_runtime
                .agent_registry
                .agents
                .contains_key(&changed_agent_id)
            {
                self.emit_agent_stats_updated_from(&changed_agent_id, source);
            }
        }
    }

    pub(super) fn attach_finished_response_compaction_usage(
        &self,
        response: &mut ProviderResponseFinished,
        input_tokens: Option<u64>,
    ) {
        response.compaction_original_input_tokens =
            input_tokens.or(response.compaction_original_input_tokens);
        response.compaction_output_tokens = response
            .usage
            .as_ref()
            .map(|usage| usage.response_received_tokens)
            .or(response.compaction_output_tokens);
    }

    pub(super) fn is_non_tool_extension_query(&self, cid: &AgentId) -> bool {
        self.agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(Self::agent_uses_non_tool_prompt_surface)
    }

    /// Return whether the current extension side query requires the restricted
    /// non-tool surface.
    pub(super) fn agent_uses_non_tool_prompt_surface(agent: &Agent) -> bool {
        matches!(
            agent.identity.originator,
            tau_proto::PromptOriginator::Extension { .. }
        ) && agent.identity.parent_tool_call_id.is_none()
            && !agent.identity.restored_tool_backed_start
            && !Self::is_receiving_endpoint(agent)
    }

    /// Identify the durable lifecycle purpose assigned by peer auto-start.
    pub(super) fn is_peer_entrypoint_agent(agent: &Agent) -> bool {
        agent.identity.peer_entrypoint_endpoint
    }

    /// Ordinary receivers retain their lifecycle after each response.
    pub(super) fn is_receiving_endpoint(agent: &Agent) -> bool {
        Self::is_peer_entrypoint_agent(agent) || agent.identity.bridge_receiver_endpoint
    }

    #[cfg(test)]
    pub(super) fn normalize_finished_response_tool_calls(
        &mut self,
        response: &mut ProviderResponseFinished,
        tool_calls: &mut Vec<AgentToolCall>,
        is_non_tool_ext_query: bool,
        tool_calls_with_non_tool_stop: bool,
        declaration: tau_proto::ObservationId,
    ) -> NormalizedFinishedToolCalls {
        let prepared = self.prepare_finished_response_tool_calls(
            response,
            tool_calls,
            is_non_tool_ext_query,
            tool_calls_with_non_tool_stop,
            declaration,
        );
        for entry in &prepared.calls {
            self.prompt_coordination
                .prompt_runtime
                .record_tool_call_prompt(entry.call.id.clone(), response.agent_prompt_id.clone());
        }
        prepared
    }

    /// Normalizes the supplied candidate and call list without registering tool
    /// ownership or changing the harness. Declaration identity is caller-owned.
    pub(super) fn prepare_finished_response_tool_calls(
        &self,
        response: &mut ProviderResponseFinished,
        tool_calls: &mut Vec<AgentToolCall>,
        is_non_tool_ext_query: bool,
        tool_calls_with_non_tool_stop: bool,
        declaration: tau_proto::ObservationId,
    ) -> NormalizedFinishedToolCalls {
        let mut normalization = FinishedToolCallNormalization::new(
            response,
            self.known_tool_call_ids(),
            is_non_tool_ext_query,
            tool_calls_with_non_tool_stop,
        );
        let mut calls = tool_calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                self.prepare_finished_response_tool_call(response, index, call, &mut normalization)
            })
            .collect::<Vec<_>>();
        Self::rewrite_finished_response_tool_call_items(response, &mut calls, declaration);
        *tool_calls = calls.iter().map(|entry| entry.call.clone()).collect();
        NormalizedFinishedToolCalls {
            invalid_errors: normalization.invalid_errors,
            calls,
        }
    }

    /// Freezes one normalized call's routing policy without registering its
    /// prompt ownership.
    fn prepare_finished_response_tool_call(
        &self,
        response: &ProviderResponseFinished,
        index: usize,
        call: &AgentToolCall,
        normalization: &mut FinishedToolCallNormalization,
    ) -> NormalizedFinishedToolCall {
        let mut call = call.clone();
        normalization.normalize_call_id(index, &mut call);
        let selected_spec =
            self.resolve_enabled_tool_spec_for_prompt(&call.name, &response.agent_prompt_id);
        let background_support = selected_spec
            .and_then(|spec| spec.background_support)
            .unwrap_or_else(BackgroundSupport::default_effective);
        let turn_categories = selected_spec.map_or_else(ToolTurnCategories::default, |spec| {
            ToolTurnCategories::from_tags(&spec.tags)
        });
        NormalizedFinishedToolCall {
            call,
            background_support,
            turn_categories,
        }
    }

    pub(super) fn rewrite_finished_response_tool_call_items(
        response: &mut ProviderResponseFinished,
        normalized_calls: &mut [NormalizedFinishedToolCall],
        declaration: tau_proto::ObservationId,
    ) {
        let mut normalized_calls_iter = normalized_calls.iter_mut();
        for (index, item) in response.output_items.iter_mut().enumerate() {
            let ContextItem::ToolCall(original_call) = item else {
                continue;
            };
            let entry = normalized_calls_iter
                .next()
                .expect("tool-call normalization count should match output items");
            let item_index =
                u32::try_from(index).expect("provider output item index must fit protocol bounds");
            entry.call.call_ref = Some(tau_proto::ToolCallRef {
                declaration,
                item_index,
            });
            original_call.call_id.clone_from(&entry.call.id);
            original_call.name.clone_from(&entry.call.name);
            original_call.tool_type = entry.call.tool_type;
            original_call.arguments.clone_from(&entry.call.arguments);
        }
        let normalization_is_exhausted = normalized_calls_iter.next().is_none();
        // ast-grep-ignore: debug-assert-expression-must-not-mutate
        debug_assert!(normalization_is_exhausted);
    }

    pub(super) fn publish_finished_response_for_agent(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
        response: &ProviderResponseFinished,
        completion: Option<AgentPublishCompletion>,
        notify_watchers: bool,
    ) {
        // Publish via the owning agent's branch — when text is
        // present the AgentTree fold appends an assistant response as a
        // child of `tree.head`, so an unsnapped publish would land on
        // whichever branch happened to be at `tree.head` (e.g. after
        // a sibling side conv's teardown touched another branch).
        // `publish_for_agent` snaps and updates `c.head`.
        self.enqueue_finished_response_for_timing(
            cid,
            source,
            response,
            completion,
            notify_watchers,
        );
        self.clear_finished_response_prompt_route(&response.agent_prompt_id);
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid)
            && conv.dispatch.in_flight_prompt.as_ref() == Some(&response.agent_prompt_id)
        {
            conv.dispatch.in_flight_prompt = None;
            // Canonical publication may synchronously settle the turn or start
            // tools while the old prompt still makes stats report Responding.
            // Refresh only after clearing that exact owner; a newer synchronous
            // successor must retain its own marker and activity.
            self.emit_agent_stats_updated(cid);
        }
    }

    /// Classify a normalized terminal as extension-originated side-conversation
    /// work without mutating terminal state.
    pub(super) fn classify_side_conversation_terminal(
        &self,
        side: SideConversationTerminalClassification<'_>,
    ) -> ProviderTerminalPlan {
        let SideConversationTerminalClassification {
            cid,
            response,
            requested_tool_calls,
            is_non_tool_ext_query,
        } = side;
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(Self::is_receiving_endpoint)
        {
            return ProviderTerminalPlan::Other;
        }
        let Some(active_originator) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .map(|agent| &agent.identity.originator)
        else {
            return ProviderTerminalPlan::Other;
        };
        // A tool completion can synchronously dispatch another prompt while the
        // delegate's terminal StartAgentResult is being published. The prompt
        // retains the old extension originator, but the delegate is detached
        // before its response arrives. Do not treat that stale response as a
        // second completion of the already-finished start request.
        if active_originator != &response.originator {
            return ProviderTerminalPlan::Other;
        }
        let Some((name, query_id)) = Self::finished_response_side_originator(
            active_originator,
            requested_tool_calls,
            is_non_tool_ext_query,
        ) else {
            return ProviderTerminalPlan::Other;
        };
        ProviderTerminalPlan::SideConversation(SideConversationTerminalPlan { name, query_id })
    }

    /// Execute the unchanged eager side-conversation completion after canonical
    /// response publication has been offered.
    pub(super) fn reduce_side_conversation_terminal(
        &mut self,
        cid: &AgentId,
        terminal: EagerSideConversationTerminal,
    ) {
        let EagerSideConversationTerminal {
            plan: SideConversationTerminalPlan { name, query_id },
            response,
            is_non_tool_ext_query,
            assistant_text,
            tool_effect,
            source,
        } = terminal;
        let (requested_tool_calls, tool_call_count) = match tool_effect {
            SideConversationToolEffect::ClearPromptSnapshot => {
                self.clear_prompt_tool_snapshot(&response.agent_prompt_id);
                (false, 0)
            }
            SideConversationToolEffect::Reject(normalized_tool_calls) => {
                let tool_call_count = normalized_tool_calls.calls.len();
                self.reject_finished_side_conversation_tool_calls(
                    cid,
                    normalized_tool_calls,
                    source,
                );
                (true, tool_call_count)
            }
        };
        if self.finished_side_conversation_continues_for_pending_message_wake(
            cid,
            response,
            requested_tool_calls,
            is_non_tool_ext_query,
        ) {
            self.dispatch_prompt_after_publish_idle(cid);
            return;
        }
        let error = Self::finished_side_conversation_error(
            response,
            is_non_tool_ext_query,
            requested_tool_calls,
            assistant_text,
            tool_call_count,
        );
        let result = tau_proto::StartAgentResult {
            query_id: query_id.clone(),
            text: assistant_text.unwrap_or_default().to_owned(),
            error,
        };
        self.deliver_finished_side_conversation_result(cid, &name, &query_id, result, source);
        self.complete_finished_side_conversation(cid, Some(&response.agent_prompt_id));
    }

    /// Return whether a side-conversation terminal will continue in the same
    /// outer turn to process a pending agent-message wake.
    pub(super) fn finished_side_conversation_continues_for_pending_message_wake(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        requested_tool_calls: bool,
        is_non_tool_ext_query: bool,
    ) -> bool {
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return false;
        };
        !Self::is_receiving_endpoint(agent)
            && agent.identity.originator == response.originator
            && Self::finished_response_side_originator(
                &agent.identity.originator,
                requested_tool_calls,
                is_non_tool_ext_query,
            )
            .is_some()
            && self.has_pending_agent_message_wake(cid)
    }

    pub(super) fn finished_response_side_originator(
        originator: &PromptOriginator,
        requested_tool_calls: bool,
        is_non_tool_ext_query: bool,
    ) -> Option<(ExtensionName, String)> {
        if let tau_proto::PromptOriginator::Extension { name, query_id } = originator
            && (!requested_tool_calls || is_non_tool_ext_query)
        {
            return Some((name.clone(), query_id.clone()));
        }
        None
    }

    pub(super) fn reject_finished_side_conversation_tool_calls(
        &mut self,
        cid: &AgentId,
        normalized_tool_calls: &mut NormalizedFinishedToolCalls,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let remaining_calls: Vec<ToolCallId> = normalized_tool_calls
            .calls
            .iter()
            .map(|entry| entry.call.id.clone())
            .collect();
        self.register_finished_response_pending_tools(&normalized_tool_calls.calls);
        self.set_agent_turn_state(
            cid,
            AgentTurnState::ToolsRunning {
                remaining_calls: remaining_calls.into(),
            },
        );
        for entry in &normalized_tool_calls.calls {
            let message = normalized_tool_calls
                .invalid_errors
                .remove(&entry.call.id)
                .unwrap_or_else(|| format!("refusing to execute tool call `{}`", entry.call.name));
            self.reject_agent_tool_call_before_dispatch_inner(
                cid,
                &entry.call,
                entry.call.name.clone(),
                (message, None),
                false,
                source,
            );
        }
    }

    pub(super) fn finished_side_conversation_error(
        response: &ProviderResponseFinished,
        is_non_tool_ext_query: bool,
        requested_tool_calls: bool,
        _assistant_text: Option<&str>,
        tool_call_count: usize,
    ) -> Option<String> {
        if is_non_tool_ext_query && requested_tool_calls {
            Some(format!(
                "non-tool extension query attempted to call {tool_call_count} tool(s); refusing to execute"
            ))
        } else if matches!(
            response.stop_reason,
            ProviderStopReason::Length
                | ProviderStopReason::Error
                | ProviderStopReason::RepetitionDetected
        ) {
            Some(format!(
                "provider failure: {}",
                response
                    .failure_kind
                    .unwrap_or(tau_proto::ProviderFailureKind::Unknown)
                    .as_str()
            ))
        } else {
            None
        }
    }

    pub(super) fn deliver_finished_side_conversation_result(
        &mut self,
        cid: &AgentId,
        name: &ExtensionName,
        query_id: &str,
        result: tau_proto::StartAgentResult,
        result_source: Option<&tau_proto::ConnectionId>,
    ) {
        let source = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|c| c.identity.source_connection.clone());
        if let Some(source) = source {
            if &source == harness_connection_id() {
                self.publish_event(
                    Some(crate::harness::harness_connection_id()),
                    Event::StartAgentResult(result),
                );
            } else {
                let _ = self.runtime_io.bus.send_to(
                    &source,
                    result_source,
                    HarnessOutputMessage::deliver(Event::StartAgentResult(result)),
                );
            }
        } else {
            let agent_id = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.identity.agent_id.clone())
                .unwrap_or_else(|| cid.clone());
            self.agent_runtime
                .agent_watch
                .pending_unload_reasons
                .insert(
                    agent_id.to_string(),
                    tau_proto::AgentWatchLifecycleReason::RestoredDelegationRouteLost,
                );
            tracing::error!(
                target: "tau_harness::agent_lifecycle",
                %agent_id,
                %query_id,
                extension = %name,
                reason = "no_source_connection",
                action = "unload",
                "start-agent result route lost"
            );
            self.emit_harness_failure(&format!(
                "agent_id={agent_id} query_id={query_id} extension={name} \
                 reason=no_source_connection action=unload"
            ));
        }
    }

    /// Completes extension-originated work after a terminal standalone
    /// compaction failure, using only a safe categorical error.
    pub(super) fn complete_failed_compaction_side_conversation(
        &mut self,
        cid: &AgentId,
        source: Option<&tau_proto::ConnectionId>,
    ) -> bool {
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(Self::is_receiving_endpoint)
        {
            return false;
        }
        let Some((name, query_id)) =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| {
                    if let PromptOriginator::Extension { name, query_id } =
                        &agent.identity.originator
                    {
                        Some((name.clone(), query_id.clone()))
                    } else {
                        None
                    }
                })
        else {
            return false;
        };
        self.deliver_finished_side_conversation_result(
            cid,
            &name,
            &query_id,
            tau_proto::StartAgentResult {
                query_id: query_id.clone(),
                text: String::new(),
                error: Some("provider failure: compaction".to_owned()),
            },
            source,
        );
        self.complete_finished_side_conversation(cid, None);
        true
    }

    pub(super) fn complete_finished_side_conversation(
        &mut self,
        cid: &AgentId,
        completed_prompt_id: Option<&AgentPromptId>,
    ) {
        let keep_parented_conversation = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|conv| {
                conv.identity.parent_tool_call_id.is_some()
                    || conv.identity.parent_agent_id.is_some()
                    || conv.identity.restored_tool_backed_start
            });
        let replacement_prompt_in_flight = keep_parented_conversation
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|conv| conv.dispatch.in_flight_prompt.as_ref())
                .is_some_and(|prompt_id| Some(prompt_id) != completed_prompt_id);
        let replacement_tool_terminal_in_flight = keep_parented_conversation
            && self
                .tool_routing
                .tool_runtime
                .tool_agents
                .iter()
                .any(|(call_id, owner)| {
                    owner == cid
                        && !self
                            .tool_routing
                            .tool_runtime
                            .tool_turn
                            .is_backgrounded(call_id)
                });
        // Release before removing or detaching the side agent so
        // queued descendants can still resolve their parent agent
        // while starting. Active descendants keep their own copied state.
        // Result delivery can synchronously dispatch a replacement
        // prompt, so do not overwrite that prompt's running state while
        // detaching the old request. Older background tools have already closed
        // their foreground rounds and cannot own that replacement turn; keeping
        // their routing alive must not strand the completed delegate as
        // thinking.
        if !replacement_prompt_in_flight && !replacement_tool_terminal_in_flight {
            self.set_agent_turn_state(cid, AgentTurnState::Idle);
        }
        self.release_start_agent_request(cid);
        if keep_parented_conversation {
            self.detach_completed_parented_start_agent(cid);
        } else {
            self.remove_agent_expected(cid);
        }
        self.try_advance_queue();
    }

    pub(super) fn dispatch_finished_response_tool_calls(
        &mut self,
        cid: &AgentId,
        mut normalized_tool_calls: NormalizedFinishedToolCalls,
        source: Option<&tau_proto::ConnectionId>,
    ) -> Result<(), HarnessError> {
        // Tool calls to execute — agent stays busy. After all
        // tools complete, maybe_complete_agent_turn drains any
        // prompts queued via `pending_prompts` (publishing one
        // `AgentPromptSteered` each, which folds them as
        // `UserMessage` entries onto this agent's branch)
        // and sends a new prompt with the results plus those
        // steering messages.
        // Malformed provider call ids were normalized before the assistant
        // response was published. Keep them in the turn as synthetic
        // rejected calls so the next model prompt sees a matched
        // tool-call/tool-error pair instead of the harness returning an
        // event-loop error or overwriting duplicate map entries.
        let remaining_calls: Vec<ToolCallId> = normalized_tool_calls
            .calls
            .iter()
            .map(|entry| entry.call.id.clone())
            .collect();
        self.register_finished_response_pending_tools(&normalized_tool_calls.calls);
        self.set_agent_turn_state(
            cid,
            AgentTurnState::ToolsRunning {
                remaining_calls: remaining_calls.into(),
            },
        );
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|conv| conv.dispatch.pending_cancel.is_some())
        {
            self.apply_pending_cancel_for_agent(cid);
            return Ok(());
        }
        // Queue well-formed tool calls and turn malformed calls into
        // model-visible errors. The turn machine preserves provider order
        // for calls that are safe to dispatch.
        // This path runs only after terminal publication commits. The advisory
        // uses the ordinary internal-prompt queue, so it cannot replace a tool
        // result or turn a successful call into the rejected-output lifecycle.
        if normalized_tool_calls.calls.iter().any(|entry| {
            !normalized_tool_calls
                .invalid_errors
                .contains_key(&entry.call.id)
                && repetitive_tool_arguments(&entry.call.arguments)
        }) && let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid)
        {
            let notice = tau_proto::ContextNotice::builder(
                "A completed tool input contained substantial exact repetition. \
                 If intentional, continue normally; otherwise change approach rather \
                 than repeating it. This advisory does not reject the tool call.",
            );
            agent
                .dispatch
                .pending_prompts
                .push_back(PendingPrompt::internal(
                    notice.render(&[]).expect("fixed harness notice"),
                ));
        }
        // Only change dispatch order. The published declarations, item indices
        // and remaining-call order still belong to the provider.
        normalized_tool_calls
            .calls
            .sort_by_key(|entry| entry.call.name.as_str() == super::subagents_tool::WAIT_TOOL_NAME);
        let mut phases = HashMap::new();
        for entry in normalized_tool_calls.calls {
            let call = entry.call;
            let response_phase = self.direct_response_phase(&call, &mut phases);
            if let Some(message) = normalized_tool_calls.invalid_errors.remove(&call.id) {
                self.reject_agent_tool_call_before_dispatch_from(
                    cid,
                    &call,
                    call.name.clone(),
                    (message, None),
                    source,
                );
            } else {
                self.tool_routing.tool_runtime.tool_turn.push_from(
                    cid.clone(),
                    call,
                    entry.background_support,
                    source.cloned(),
                    entry.turn_categories,
                    response_phase,
                );
            }
        }
        self.drain_pending_tool_invocations()
    }

    /// Count declarations rather than starts: an omitted barrier must leave a
    /// gap.
    fn direct_response_phase(
        &self,
        call: &AgentToolCall,
        phases: &mut HashMap<tau_proto::ConnectionId, u32>,
    ) -> Option<tau_proto::ToolResponsePhase> {
        let runtime = &self.prompt_coordination.prompt_runtime;
        let prompt = runtime.tool_call_prompt(&call.id)?;
        let spec = self.resolve_enabled_tool_spec_for_prompt(&call.name, prompt)?;
        let connections = runtime.tool_routing.backing_tool_connections.get(prompt)?;
        let connection = connections.get(&spec.name)?;
        let barrier = |tool: &tau_proto::ToolSpec| {
            tool.tags
                .iter()
                .any(|tag| tag.as_str() == tau_proto::RESPONSE_BARRIER_TOOL_TAG)
        };
        if !runtime
            .tool_specs
            .get(prompt)?
            .iter()
            .any(|tool| barrier(tool) && connections.get(&tool.name) == Some(connection))
        {
            return None;
        }
        let count = phases.entry(connection.clone()).or_default();
        let phase = tau_proto::ToolResponsePhase {
            declaration: call.call_ref?.declaration,
            preceding_barriers: *count,
        };
        if barrier(spec) {
            *count += 1;
        }
        Some(phase)
    }

    pub(super) fn register_finished_response_pending_tools(
        &mut self,
        normalized_calls: &[NormalizedFinishedToolCall],
    ) {
        for entry in normalized_calls {
            self.tool_routing.tool_runtime.pending_tools.insert(
                entry.call.id.clone(),
                PendingTool {
                    cancellable: false,
                    name: entry.call.name.clone(),
                    internal_name: entry.call.name.clone(),
                    tool_type: entry.call.tool_type,
                    provider_media: None,
                    image_storage: Default::default(),
                },
            );
        }
        self.extend_cache_refresh_tool_window(
            normalized_calls.iter().map(|entry| entry.call.id.clone()),
        );
    }

    pub(super) fn extend_cache_refresh_tool_window(
        &mut self,
        call_ids: impl IntoIterator<Item = ToolCallId>,
    ) {
        self.provider_runtime
            .cache_refresh_tool_window_calls
            .extend(call_ids);
        if !self
            .provider_runtime
            .cache_refresh_tool_window_calls
            .is_empty()
        {
            self.provider_runtime.cache_residency.open_tool_window();
        }
    }

    /// Derive the current reasoning-only run's replay-safe continuation plan.
    #[cfg(test)]
    pub(super) fn derive_output_length_continuation(
        &mut self,
        cid: &AgentId,
        response: &mut ProviderResponseFinished,
        operation: tau_proto::PromptOperation,
        requested_tool_calls: bool,
    ) {
        let prepared =
            self.prepare_output_length_continuation(cid, response, operation, requested_tool_calls);
        response.output_length_disposition = prepared.disposition.clone();
        self.apply_output_length_preparation(cid, prepared);
    }

    /// Install exactly the continuation identity and plan admitted by
    /// preparation.
    pub(super) fn apply_output_length_preparation(
        &mut self,
        cid: &AgentId,
        prepared: prepared_output_length_continuation::PreparedOutputLengthContinuation,
    ) {
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            if let Some(next_prompt_index) = prepared.next_prompt_index {
                agent.dispatch.next_prompt_index = next_prompt_index;
            }
            if let Some(plan) = prepared.plan {
                agent.turn.output_length_continuation =
                    path_crate_agent::OutputLengthContinuationState::Planned(plan);
            }
        }
    }

    /// Projects canonical output-length fields without reserving identities or
    /// installing continuation ownership.
    pub(super) fn prepare_output_length_continuation(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        operation: tau_proto::PromptOperation,
        requested_tool_calls: bool,
    ) -> prepared_output_length_continuation::PreparedOutputLengthContinuation {
        let mut prepared =
            prepared_output_length_continuation::PreparedOutputLengthContinuation::default();
        let lineage_owner =
            self.agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| {
                    self.session_runtime
                        .agent_store
                        .agent(agent.identity.agent_id.as_deref()?)
                        .and_then(|tree| {
                            tree.output_length_lineage_owner_for_prompt(&response.agent_prompt_id)
                        })
                })
                .filter(|owner| {
                    self.agent_runtime.agent_registry.agents.get(cid).is_some_and(|agent| {
                    matches!(
                        &agent.turn.output_length_continuation,
                        path_crate_agent::OutputLengthContinuationState::Active(continuation)
                            if continuation.plan.owner == *owner
                    )
                })
                });
        if let Some(owner) = lineage_owner {
            let outcome = if response.stop_reason == ProviderStopReason::Length {
                tau_proto::OutputLengthContinuationOutcome::Incomplete
            } else if response.error.is_some()
                || response.failure_kind.is_some()
                || matches!(
                    response.stop_reason,
                    ProviderStopReason::Error | ProviderStopReason::RepetitionDetected
                )
            {
                tau_proto::OutputLengthContinuationOutcome::Failed
            } else {
                tau_proto::OutputLengthContinuationOutcome::Completed
            };
            prepared.disposition = tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outer_turn_id: owner.outer_turn_id,
                source_agent_prompt_id: owner.source_agent_prompt_id,
                ordinal: owner.ordinal,
                outcome,
                // The finish bit must reflect the actual post-suppression
                // tool continuation. A ToolCalls stop with zero calls is
                // reconciled to end_turn and owes its finish; an EndTurn
                // with calls dispatches them and owes none.
                outer_turn_finish_owed: !requested_tool_calls
                    && response.stop_reason != ProviderStopReason::Continue,
            };
            return prepared;
        }
        let replay_safe_adapter = response.backend.as_ref().is_some_and(|backend| {
            matches!(
                backend.kind,
                tau_proto::ProviderBackendKind::ChatCompletions
                    | tau_proto::ProviderBackendKind::PublicResponses
            )
        });
        let ordinary_user_conversation = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| agent.identity.originator.is_user());
        if operation != tau_proto::PromptOperation::Inference
            || !ordinary_user_conversation
            || !replay_safe_adapter
            || response.stop_reason != ProviderStopReason::Length
            || response.error.is_some()
            || response.failure_kind.is_some()
            || requested_tool_calls
            || !response.has_replay_safe_reasoning_only_output()
        {
            return prepared;
        }
        let Some(agent) = self.agent_runtime.agent_registry.agents.get(cid) else {
            return prepared;
        };
        let Some(outer_turn_id) = agent.turn.outer_turn.active_id().cloned() else {
            return prepared;
        };
        if agent.turn.output_length_continuation.outer_turn_id() == Some(&outer_turn_id) {
            return prepared;
        }
        let Some(agent_id) = agent.identity.agent_id.as_deref() else {
            return prepared;
        };
        let successor_agent_prompt_id = tau_proto::AgentPromptId::parse(format!(
            "ap-{agent_id}-{}",
            agent.dispatch.next_prompt_index
        ))
        .expect("known-safe AgentPromptId must be valid");
        prepared.next_prompt_index = Some(agent.dispatch.next_prompt_index.saturating_add(1));
        let owner = tau_proto::OutputLengthContinuationOwner {
            source_agent_prompt_id: response.agent_prompt_id.clone(),
            outer_turn_id: outer_turn_id.clone(),
            ordinal: 1,
        };
        let source_checkpoint = self
            .session_runtime
            .agent_store
            .agent(agent_id)
            .and_then(|tree| tree.marked_inference_checkpoint(&response.agent_prompt_id))
            .cloned();
        let Some(source_checkpoint) = source_checkpoint else {
            return prepared;
        };
        prepared.plan = Some(path_crate_agent::OutputLengthContinuationPlan {
            agent_prompt_id: successor_agent_prompt_id.clone(),
            owner,
            dispatch: path_crate_agent::InferenceDispatchOwnership {
                model: source_checkpoint.model,
                operation: source_checkpoint.operation,
                activation_cut: source_checkpoint.activation_cut,
            },
        });
        prepared.disposition = tau_proto::OutputLengthDisposition::ContinuationPlanned {
            outer_turn_id,
            successor_agent_prompt_id,
            ordinal: 1,
            limit: 1,
        };
        prepared
    }

    pub(super) fn complete_finished_response_without_tool_calls(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        assistant_text: Option<&str>,
    ) {
        self.clear_prompt_tool_snapshot(&response.agent_prompt_id);
        self.project_committed_terminal_incomplete(cid, response);
        if matches!(
            response.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
        ) {
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent
                    .dispatch
                    .pending_prompts
                    .push_back(PendingPrompt::output_length_continuation());
                // This is an inference round boundary, not an outer-turn
                // running-to-idle transition. Keep lifecycle and the committed
                // continuation reservation active while the steer is folded.
                agent.turn.turn_state = AgentTurnState::Idle;
            }
            let completion = AgentPublishCompletion::OutputLengthSteer {
                batch_parent: self
                    .selected_head_for_agent(cid)
                    .unwrap_or(tau_proto::AgentHead::Root),
                owned_publication: None,
            };
            self.fold_pending_prompts_as_steered_with_completion(cid, Some(completion));
            self.dispatch_activation_after_publish_idle(cid);
            return;
        }
        if response.stop_reason == ProviderStopReason::RepetitionDetected {
            self.handle_loop_guard_trigger(
                cid,
                "provider-repetition-detected".to_owned(),
                "provider detected a tight exact stream repetition".to_owned(),
            );
        } else {
            self.record_assistant_loop_signature(cid, assistant_text);
        }
        self.set_agent_turn_state(cid, AgentTurnState::Idle);
        if matches!(
            response.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationTerminal {
                outcome: tau_proto::OutputLengthContinuationOutcome::Cancelled,
                ..
            }
        ) {
            return;
        }
        if self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|conv| {
                conv.dispatch
                    .pending_prompts
                    .iter()
                    .any(PendingPrompt::is_loop_guard)
            })
        {
            self.fold_pending_prompts_as_steered(cid);
            self.dispatch_prompt_after_publish_idle(cid);
            return;
        }
        // No tool calls — this agent's turn is done. Drain
        // any queued prompts (on this or other agents) that
        // are now eligible to dispatch.
        self.try_advance_queue();
    }

    /// Publish sticky incomplete state only from the canonical post-commit
    /// response after interception and cancellation arbitration finish.
    pub(super) fn project_committed_terminal_incomplete(
        &mut self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
    ) {
        if response.stop_reason != ProviderStopReason::Length
            || matches!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
            )
            || self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .is_some_and(|agent| agent.turn.lifecycle_notification_only_turn)
        {
            return;
        }
        let selected_terminal = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.as_deref())
            .and_then(|agent_id| self.session_runtime.agent_store.agent(agent_id))
            .and_then(tau_core::AgentTree::output_length_terminal_incomplete)
            .is_some_and(|terminal| terminal.agent_prompt_id == response.agent_prompt_id);
        if !selected_terminal {
            return;
        }
        let Some(public_id) = self.ensure_agent_id_for_agent(cid) else {
            return;
        };
        self.update_agent_watch_provider_status(
            &public_id,
            tau_proto::AgentWatchProviderStatusNotification {
                session_id: self.session_runtime.current_session_id.clone(),
                subscription_id: String::new(),
                turn_generation: self
                    .agent_runtime
                    .agent_registry
                    .agents
                    .get(cid)
                    .map_or(tau_proto::AgentOuterTurnGeneration::initial(), |agent| {
                        agent.turn.turn_generation
                    }),
                agent_prompt_id: response.agent_prompt_id.clone(),
                state: tau_proto::AgentWatchProviderState::TerminalIncomplete {
                    category: tau_proto::AgentWatchProviderCategory::OutputLength,
                    attempt: response.provider_attempt.get(),
                },
                initial: false,
            },
        );
    }

    /// Classify final-status ownership without changing the status snapshot
    /// used by later outer-turn policy evaluation. Tool terminals leave it
    /// unchanged.
    pub(super) fn prepare_final_status_provider_terminal(
        &self,
        cid: &AgentId,
        response: &ProviderResponseFinished,
        requested_tool_calls: bool,
        trailers: &[response_trailer::ResponseTrailer],
    ) -> (ProviderTerminalPlan, Option<bool>) {
        if requested_tool_calls || response.stop_reason == ProviderStopReason::Continue {
            return (ProviderTerminalPlan::Other, None);
        }
        let successful = response.error.is_none()
            && response.failure_kind.is_none()
            && !matches!(
                response.stop_reason,
                ProviderStopReason::Length
                    | ProviderStopReason::Error
                    | ProviderStopReason::RepetitionDetected
            );
        let status_was_available = self
            .prompt_coordination
            .prompt_runtime
            .trailer_prompts
            .status
            .contains(&response.agent_prompt_id);
        let plan = match self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| {
                let mut preview;
                let status = if trailers.is_empty() {
                    &agent.turn.work_status
                } else {
                    preview = agent.turn.work_status.clone();
                    let now = Instant::now();
                    for report in trailers
                        .iter()
                        .filter_map(response_trailer::ResponseTrailer::report)
                    {
                        preview.report_in_turn_at(
                            report.clone(),
                            agent.turn.outer_turn.active_id(),
                            now,
                            false,
                        );
                    }
                    &preview
                };
                if successful && status.has_settled_report_in(agent.turn.outer_turn.active_id()) {
                    return None;
                }
                status.decide_final(successful)
            }) {
            Some(path_crate_agent::FinalStatusDecision::Challenge) => {
                ProviderTerminalPlan::FinalStatusGated(FinalStatusGatedPlan::Challenge)
            }
            Some(path_crate_agent::FinalStatusDecision::Accept) => {
                ProviderTerminalPlan::FinalStatusGated(FinalStatusGatedPlan::Accept)
            }
            None => ProviderTerminalPlan::Other,
        };
        (plan, Some(status_was_available))
    }

    /// Classify the commit-gated automatic-compaction or pending-message-wake
    /// family after final-status ownership and eager decision effects settle.
    fn classify_automatic_compaction_or_pending_message_wake_terminal(
        AutomaticCompactionOrPendingMessageWakeClassification {
            final_status_owned,
            automatic_compaction_owned,
            continues_for_pending_message_wake,
            tool_effect,
        }: AutomaticCompactionOrPendingMessageWakeClassification,
    ) -> ProviderTerminalPlan {
        if final_status_owned
            || (!automatic_compaction_owned && !continues_for_pending_message_wake)
        {
            return ProviderTerminalPlan::Other;
        }
        ProviderTerminalPlan::AutomaticCompactionOrPendingMessageWake(
            AutomaticCompactionOrPendingMessageWakePlan { tool_effect },
        )
    }

    /// Classify one fully prepared output-length continuation source without
    /// changing runtime state.
    fn classify_output_length_continuation_source_terminal(
        &mut self,
        classification: OutputLengthContinuationSourceClassification,
    ) -> ProviderTerminalPlan {
        let OutputLengthContinuationSourceClassification {
            response,
            assistant_text,
        } = classification;
        if !matches!(
            response.output_length_disposition,
            tau_proto::OutputLengthDisposition::ContinuationPlanned { .. }
        ) {
            return ProviderTerminalPlan::Other;
        }
        ProviderTerminalPlan::OutputLengthContinuationSource(OutputLengthContinuationSourcePlan {
            reducer: CommittedOutputLengthContinuation {
                response: Box::new(self.clone_finished_response_for_timing(
                    provider_terminal_timing::ProviderTerminalStage::RetainedPlanClone,
                    response,
                )),
                assistant_text: assistant_text.map(str::to_owned),
            },
        })
    }

    /// Classify one fully prepared reserved output-length successor without
    /// changing runtime state.
    fn classify_output_length_continuation_terminal(
        OutputLengthContinuationTerminalClassification {
            final_status_challenged,
            response,
        }: OutputLengthContinuationTerminalClassification,
    ) -> ProviderTerminalPlan {
        if final_status_challenged
            || !matches!(
                response.output_length_disposition,
                tau_proto::OutputLengthDisposition::ContinuationTerminal { .. }
            )
        {
            return ProviderTerminalPlan::Other;
        }
        ProviderTerminalPlan::OutputLengthContinuationTerminal(
            OutputLengthContinuationTerminalPlan {
                reducer: CommittedGatedFinalReducer::OutputLengthContinuationTerminal,
            },
        )
    }

    /// Perform ordinary or delegated completion only after an accepted gated
    /// final crossed its semantic append boundary.
    pub(super) fn complete_committed_gated_final(
        &mut self,
        cid: &AgentId,
        terminal: CommittedGatedFinal,
    ) {
        if let CommittedOutputLengthToolEffect::Dispatch(calls) = &terminal.tool_effect {
            for entry in &calls.calls {
                self.prompt_coordination
                    .prompt_runtime
                    .record_tool_call_prompt(
                        entry.call.id.clone(),
                        terminal.response.agent_prompt_id.clone(),
                    );
            }
        }
        match terminal.reducer {
            CommittedGatedFinalReducer::Ordinary | CommittedGatedFinalReducer::Shared => {
                self.complete_committed_gated_final_state(cid, terminal);
            }
            CommittedGatedFinalReducer::AutomaticCompactionOrPendingMessageWake => {
                self.complete_committed_automatic_compaction_or_pending_message_wake(cid, terminal);
            }
            CommittedGatedFinalReducer::OutputLengthContinuationTerminal => {
                self.complete_committed_output_length_continuation_terminal(cid, terminal);
            }
        }
    }

    /// Reduce one committed automatic-compaction-owned or pending-message-wake
    /// terminal through the unchanged shared terminal projection.
    fn complete_committed_automatic_compaction_or_pending_message_wake(
        &mut self,
        cid: &AgentId,
        terminal: CommittedGatedFinal,
    ) {
        self.complete_committed_gated_final_state(cid, terminal);
    }

    /// Reduce one committed reserved output-length successor through the
    /// unchanged shared terminal projection.
    fn complete_committed_output_length_continuation_terminal(
        &mut self,
        cid: &AgentId,
        terminal: CommittedGatedFinal,
    ) {
        self.complete_committed_gated_final_state(cid, terminal);
    }

    /// Apply the existing shared committed-terminal projection.
    fn complete_committed_gated_final_state(
        &mut self,
        cid: &AgentId,
        terminal: CommittedGatedFinal,
    ) {
        let CommittedGatedFinal {
            response,
            response_contains_compaction,
            input_tokens,
            context_size_alerts,
            is_non_tool_ext_query,
            source,
            tool_effect,
            reducer: _,
        } = terminal;
        let committed_user_cancellation = response.error.as_deref() == Some("cancelled")
            && self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|agent| agent.dispatch.pending_cancel.as_ref())
                .is_some_and(|pending| {
                    pending.agent_prompt_id.as_ref() == Some(&response.agent_prompt_id)
                });
        if committed_user_cancellation {
            self.prompt_coordination
                .canceled_prompts
                .insert(response.agent_prompt_id.clone());
            if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
                agent.dispatch.pending_cancel = None;
                agent.dispatch.pending_prompts.clear();
                agent.turn.terminal_notice_eligible = false;
            }
        }
        let (requested_tool_calls, mut normalized_tool_calls) = match tool_effect {
            CommittedOutputLengthToolEffect::None => {
                (false, NormalizedFinishedToolCalls::default())
            }
            CommittedOutputLengthToolEffect::Dispatch(calls) => (true, calls),
        };
        let successful = response.error.is_none()
            && response.failure_kind.is_none()
            && !matches!(
                response.stop_reason,
                ProviderStopReason::Length
                    | ProviderStopReason::Error
                    | ProviderStopReason::RepetitionDetected
            );
        if response_contains_compaction {
            self.clear_agent_context_usage(cid);
            self.begin_new_agent_context(cid);
        } else if successful {
            self.queue_crossed_context_size_alerts_for_prompt(
                cid,
                &response.agent_prompt_id,
                input_tokens,
                &context_size_alerts,
            );
        }
        // A completed nonterminal response owns another ordinary inference, not
        // a final-status challenge, watcher final, or side-conversation result.
        // Publication/cancellation arbitration has already fixed this terminal.
        if response.stop_reason == ProviderStopReason::Continue && !requested_tool_calls {
            self.continue_after_committed_response(cid);
            return;
        }
        let assistant_text = assistant_text_from_output_items(&response.output_items);
        let notify_watchers = !matches!(
            response.originator,
            tau_proto::PromptOriginator::Extension { .. }
        ) && self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .is_some_and(|agent| !agent.turn.lifecycle_notification_only_turn);
        if !response.recovery_disposition.plans_compaction() {
            match self.classify_side_conversation_terminal(SideConversationTerminalClassification {
                cid,
                response: &response,
                requested_tool_calls,
                is_non_tool_ext_query,
            }) {
                ProviderTerminalPlan::SideConversation(plan) => {
                    self.reduce_side_conversation_terminal(
                        cid,
                        EagerSideConversationTerminal {
                            plan,
                            response: &response,
                            is_non_tool_ext_query,
                            assistant_text: assistant_text.as_deref(),
                            tool_effect: if requested_tool_calls {
                                SideConversationToolEffect::Reject(&mut normalized_tool_calls)
                            } else {
                                SideConversationToolEffect::ClearPromptSnapshot
                            },
                            source: source.as_ref(),
                        },
                    );
                    return;
                }
                ProviderTerminalPlan::Other => {}
                ProviderTerminalPlan::StandaloneCompaction(_)
                | ProviderTerminalPlan::ReactiveContextRecovery(_)
                | ProviderTerminalPlan::FinalStatusGated(_)
                | ProviderTerminalPlan::AutomaticCompactionOrPendingMessageWake(_)
                | ProviderTerminalPlan::OutputLengthContinuationSource(_)
                | ProviderTerminalPlan::OutputLengthContinuationTerminal(_) => {
                    unreachable!(
                        "unrelated provider-terminal family reached committed side-conversation classification"
                    )
                }
            }
        }
        if notify_watchers
            && !requested_tool_calls
            && successful
            && let Some(message) = assistant_text.clone()
            && !message.trim().is_empty()
        {
            self.notify_agent_watchers_about_response(cid, message);
        }
        if requested_tool_calls {
            if let Err(error) = self.dispatch_finished_response_tool_calls(
                cid,
                normalized_tool_calls,
                source.as_ref(),
            ) {
                self.emit_harness_failure(&format!(
                    "failed to dispatch committed output-length successor tools: {error}"
                ));
                self.terminalize_owned_dispatch_error(cid, error.to_string());
            }
        } else {
            self.complete_finished_response_without_tool_calls(
                cid,
                &response,
                assistant_text.as_deref(),
            );
        }
    }

    /// Dispatch a challenged candidate as an inner continuation without closing
    /// its durable outer turn or changing its runtime generation.
    pub(super) fn continue_after_gated_final_challenge(&mut self, cid: &AgentId) {
        if let Some(agent) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            agent.turn.turn_state = AgentTurnState::Idle;
        }
        self.fold_pending_prompts_as_steered(cid);
        self.dispatch_activation_after_publish_idle(cid);
    }

    pub(super) fn notify_work_status_transition(&mut self, cid: &AgentId) {
        let Some(agent_id) = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|agent| agent.identity.agent_id.clone())
        else {
            return;
        };
        for watcher_id in self.watchers_for_agent(&agent_id) {
            self.notify_agent_watcher_work_status(&watcher_id, &agent_id, false);
        }
        self.emit_agent_stats_updated(cid);
    }

    pub(super) fn known_tool_call_ids(&self) -> HashSet<ToolCallId> {
        let mut ids: HashSet<ToolCallId> = self
            .tool_routing
            .tool_runtime
            .tool_agents
            .keys()
            .chain(self.tool_routing.tool_runtime.pending_tools.keys())
            .chain(self.tool_routing.tool_runtime.completed_tool_calls.iter())
            .cloned()
            .collect();
        ids.extend(
            self.session_runtime
                .agent_store
                .loaded_tool_call_ids()
                .iter()
                .cloned(),
        );
        // The frozen dispatch owns the reservation until commit or discard.
        // Inspect its actual custody rather than maintaining a second lifetime.
        let publication = &self.runtime_io.publication;
        for calls in publication
            .pending_intercept
            .iter()
            .filter_map(|pending| pending.sync_head_for.as_ref()?.completion())
            .chain(
                publication
                    .deferred
                    .iter()
                    .filter_map(|pending| pending.completion()),
            )
            .chain(
                self.prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .values(),
            )
            .filter_map(AgentPublishCompletion::frozen_tool_calls)
        {
            ids.extend(calls.calls.iter().map(|entry| entry.call.id.clone()));
        }
        ids
    }

    /// Update one agent's `context_input_tokens` /
    /// `context_percent_used` from a finished agent response. Mirrors
    /// `update_context_usage` but scoped to a single conversation —
    /// the global tracker is intentionally only fed by user-agent
    /// turns so the status bar stays stable while side agents run.
    pub(super) fn update_agent_context_usage(
        &mut self,
        cid: &AgentId,
        agent_prompt_id: Option<&tau_proto::AgentPromptId>,
        model: Option<&ModelId>,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        source: Option<&tau_proto::ConnectionId>,
    ) {
        let input_tokens = input_tokens.map(tau_proto::TokenCount::new);
        let cached_tokens = cached_tokens.map(tau_proto::TokenCount::new);
        let context_window =
            model.and_then(|m| context_window_for_model(&self.provider_runtime.model_info, m));
        let percent_used = match (context_window, input_tokens) {
            (Some(w), Some(tokens)) => Some(context_percent_used(tokens, w)),
            _ => None,
        };
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.execution.context_input_tokens = input_tokens;
            conv.execution.context_cached_tokens = cached_tokens;
            conv.execution.context_usage_head = conv.identity.head;
            conv.execution.context_usage_model = model.cloned();
            conv.execution.context_usage_prompt_id = agent_prompt_id.cloned();
            conv.execution.context_percent_used = percent_used;
        }
        self.publish_event(
            source,
            Event::HarnessAgentContextUsageChanged(HarnessAgentContextUsageChanged {
                agent_id: cid.clone(),
                input_tokens: input_tokens.map(tau_proto::TokenCount::get),
                cached_tokens: cached_tokens.map(tau_proto::TokenCount::get),
                context_window: context_window.map(tau_proto::TokenCount::get),
                percent_used,
            }),
        );
        self.emit_agent_stats_updated_from(cid, source);
    }

    pub(super) fn clear_agent_context_usage(&mut self, cid: &AgentId) {
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.execution.context_input_tokens = None;
            conv.execution.context_usage_head = None;
            conv.execution.context_usage_model = None;
            conv.execution.context_usage_prompt_id = None;
            conv.execution.context_cached_tokens = None;
            conv.execution.context_percent_used = None;
            conv.execution.fired_context_size_alerts.clear();
            conv.dispatch
                .pending_prompts
                .retain(|prompt| !prompt.is_context_size_alert());
        }
    }

    /// Returns whether the provider usage baseline belongs to the selected
    /// transcript branch.
    pub(crate) fn context_usage_baseline_applies(&self, conv: &Agent) -> bool {
        let Some(agent_id) = conv.identity.agent_id.as_deref() else {
            return false;
        };
        let baseline = conv
            .execution
            .context_usage_head
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        let current_head = conv
            .identity
            .head
            .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
        self.session_runtime
            .agent_store
            .agent(agent_id)
            .is_some_and(|tree| tree.contains_head_ancestry(baseline, current_head))
    }

    /// Reconciles provider usage with the selected durable branch and publishes
    /// the complete live context and stats projections.
    pub(super) fn reconcile_agent_context_usage_for_selected_branch(&mut self, cid: &AgentId) {
        let derived = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|conv| {
                self.agent_context_usage_at(conv.identity.agent_id.as_deref()?, conv.identity.head)
            });
        let retained_root = self
            .agent_runtime
            .agent_registry
            .agents
            .get(cid)
            .and_then(|conv| {
                (conv.execution.context_usage_head.is_none()
                    && self.context_usage_baseline_applies(conv))
                .then(|| {
                    Some((
                        conv.execution.context_usage_model.clone()?,
                        conv.execution.context_input_tokens?,
                        conv.execution.context_cached_tokens.unwrap_or_default(),
                        None,
                        conv.execution.context_usage_prompt_id.clone()?,
                    ))
                })
                .flatten()
            });
        let restored = derived.or(retained_root).filter(|(model, ..)| {
            let current_model = self
                .agent_runtime
                .agent_registry
                .agents
                .get(cid)
                .and_then(|conv| self.model_for_agent_role(conv));
            (current_model.is_none() && !self.provider_runtime.model_info.contains_key(model))
                || current_model.as_ref() == Some(model)
        });
        self.clear_agent_context_usage(cid);
        let (model, input_tokens, cached_tokens, usage_head, usage_prompt_id) = restored
            .map(|(model, input, cached, head, prompt_id)| {
                (
                    Some(model),
                    Some(input),
                    Some(cached),
                    head,
                    Some(prompt_id),
                )
            })
            .unwrap_or((None, None, None, None, None));
        let context_window = model
            .as_ref()
            .and_then(|model| context_window_for_model(&self.provider_runtime.model_info, model));
        let percent_used = context_window
            .zip(input_tokens)
            .map(|(window, tokens)| context_percent_used(tokens, window));
        if let Some(conv) = self.agent_runtime.agent_registry.agents.get_mut(cid) {
            conv.execution.context_input_tokens = input_tokens;
            conv.execution.context_cached_tokens = cached_tokens;
            conv.execution.context_usage_head = usage_head;
            conv.execution.context_usage_model = model;
            conv.execution.context_usage_prompt_id = usage_prompt_id;
            conv.execution.context_percent_used = percent_used;
        }
        self.publish_event(
            None,
            Event::HarnessAgentContextUsageChanged(HarnessAgentContextUsageChanged {
                agent_id: cid.clone(),
                input_tokens: input_tokens.map(tau_proto::TokenCount::get),
                cached_tokens: cached_tokens.map(tau_proto::TokenCount::get),
                context_window: context_window.map(tau_proto::TokenCount::get),
                percent_used,
            }),
        );
        self.emit_agent_stats_updated(cid);
    }
}
