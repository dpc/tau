//! Closed grammar and resource validation for fake-provider scenarios.

use std::collections as path_std_collections;

use tau_proto::ProviderFailureKind;

use super::*;
use crate::ScenarioLaneV2;

pub(super) fn validate_v1(scenario: &ScenarioV1) -> ClientResult<()> {
    if scenario.version != 0 {
        return Err(ClientError::handler("ScenarioV1 version must be 0"));
    }
    if scenario.turns.is_empty() || scenario.turns.len() > MAX_TURNS {
        return Err(ClientError::handler("scenario must contain 1..=8 turns"));
    }
    let total_text = serde_json::to_vec(scenario)
        .map_err(|error| ClientError::handler(error.to_string()))?
        .len();
    if MAX_SCENARIO_BYTES < total_text {
        return Err(ClientError::handler("scenario exceeds 16384 bytes"));
    }
    match scenario.turns.as_slice() {
        [
            ScenarioTurnV1::MissingNativeDestination,
            ScenarioTurnV1::MissingNativeDestinationResult,
        ] => {}
        [
            ScenarioTurnV1::OwnerSkill { .. },
            ScenarioTurnV1::ToolResult { call_id, .. },
        ] if call_id.as_str() == "owner-skill" => {}
        [
            ScenarioTurnV1::Text {
                user_text: _,
                deltas,
                response,
            },
        ] if !deltas.is_empty() && deltas.len() <= MAX_DELTAS && deltas.concat() == *response => {}
        [
            ScenarioTurnV1::ToolCall {
                user_text: _,
                tool_name,
                call_id,
            },
            ScenarioTurnV1::ToolResult {
                call_id: result_id,
                response: _,
            },
        ] if tool_name.as_str() == tau_ext_test_dummy::RESTART_TEST_DUMMY_TOOL_NAME
            && !call_id.is_empty()
            && call_id.len() <= 256
            && call_id == result_id => {}
        [
            ScenarioTurnV1::StatusPolicyMixedResponse { initial_status, .. },
            ScenarioTurnV1::StatusPolicyToolResult {
                initial_status: result_status,
            },
            ScenarioTurnV1::WorkingFollowupToolResult {
                initial_status: followup_status,
            },
            rest @ ..,
        ] if initial_status == result_status && result_status == followup_status => {
            let rest = if *initial_status == InitialStatusOutcome::Rejected {
                match rest {
                    [
                        ScenarioTurnV1::StatusPolicyAdvisory,
                        ScenarioTurnV1::StatusPolicyHiddenToolResults,
                        rest @ ..,
                    ] => rest,
                    _ => {
                        return Err(ClientError::handler(
                            "rejected status must exercise the advisory and hidden tools",
                        ));
                    }
                }
            } else {
                rest
            };
            if !matches!(
                rest,
                [ScenarioTurnV1::WorkingFinalStatusTrailer {
                    terminal_phase: StatusTerminalPhase::Done
                }] | [
                    ScenarioTurnV1::WorkingFinalStatusTrailer {
                        terminal_phase: StatusTerminalPhase::Blocked
                    },
                    ScenarioTurnV1::TerminalStatusToolResult { .. }
                ]
            ) {
                return Err(ClientError::handler("invalid terminal status sequence"));
            }
        }
        [
            ScenarioTurnV1::Text {
                user_text: _,
                deltas: _,
                response: _,
            },
        ] => {
            return Err(ClientError::handler(
                "text scenario requires 1..=8 deltas concatenating to the final response",
            ));
        }
        _ => {
            return Err(ClientError::handler(
                "scenario grammar must be one text turn or one supported tool sequence",
            ));
        }
    }
    Ok(())
}

/// Validates the closed version-two lane grammar and its resource bounds.
pub(super) fn validate_v2(scenario: &ScenarioV2) -> ClientResult<()> {
    if scenario.version != 0 {
        return Err(ClientError::handler("ScenarioV2 version must be 0"));
    }
    if scenario.lanes.is_empty() || scenario.lanes.len() > 8 {
        return Err(ClientError::handler("scenario must contain 1..=8 lanes"));
    }
    if serde_json::to_vec(scenario)
        .map_err(|error| ClientError::handler(error.to_string()))?
        .len()
        > MAX_SCENARIO_BYTES
    {
        return Err(ClientError::handler("scenario exceeds 16384 bytes"));
    }
    validate_parallel_shell_shape(scenario)?;
    validate_shell_stream_shape(scenario)?;
    validate_wait_all_mixed_shape(scenario)?;
    let mut ids = path_std_collections::HashSet::new();
    let mut barriers: HashMap<String, (usize, std::collections::HashSet<String>)> = HashMap::new();
    let mut dummy_call_ids = path_std_collections::HashSet::new();
    let mut core_call_ids = path_std_collections::HashSet::new();
    let mut agent_start_call_ids = path_std_collections::HashSet::new();
    let mut agent_watch_call_ids = path_std_collections::HashSet::new();
    for lane in &scenario.lanes {
        validate_v2_lane_header(lane, &mut ids)?;
        for (action_index, action) in lane.actions.iter().enumerate() {
            validate_v2_action(
                lane,
                action_index,
                action,
                scenario.lanes.len(),
                &mut dummy_call_ids,
                &mut core_call_ids,
                &mut agent_start_call_ids,
                &mut agent_watch_call_ids,
                &mut barriers,
            )?;
        }
    }
    let message_lanes = scenario
        .lanes
        .iter()
        .filter(|lane| {
            lane.actions.iter().any(|action| {
                matches!(
                    action,
                    ScenarioActionV2::MessageCall { .. }
                        | ScenarioActionV2::MessageSenderResult { .. }
                        | ScenarioActionV2::ProviderContextRawMessageCall { .. }
                        | ScenarioActionV2::ProviderContextRawMessageResult { .. }
                        | ScenarioActionV2::ProviderContextRawMessageResultOrBarrier { .. }
                        | ScenarioActionV2::MessageInbound { .. }
                        | ScenarioActionV2::MessageInboundAfterHeld { .. }
                        | ScenarioActionV2::MessageAndRawInboundAfterHeld { .. }
                        | ScenarioActionV2::MessageAndRawInboundAfterParallelTools { .. }
                )
            })
        })
        .collect::<Vec<_>>();
    let standard_message_shape = message_lanes.len() == 2
        && matches!(
            message_lanes[0].actions.as_slice(),
            [ScenarioActionV2::MessageCall {
                call_id,
                message: body,
                ..
            }, ScenarioActionV2::MessageSenderResult {
                call_id: result_id,
                message: result_body,
                ..
            }, ScenarioActionV2::Text { .. }]
                if call_id == result_id && body == result_body
        )
        && matches!(
            message_lanes[1].actions.as_slice(),
            [ScenarioActionV2::MessageInbound {
                call_id: inbound_id,
                message: inbound_body,
                ..
            }, ScenarioActionV2::Text { .. }]
                if matches!(
                    message_lanes[0].actions.first(),
                    Some(ScenarioActionV2::MessageCall {
                        call_id,
                        message,
                        ..
                    }) if call_id == inbound_id && message == inbound_body
                )
        );
    let gated_sender = message_lanes.len() == 2
        && (matches!(
             message_lanes[0].actions.as_slice(),
             [ScenarioActionV2::MessageCall {
                call_id,
                message: body,
                ..
            }, ScenarioActionV2::MessageSenderResult {
                call_id: result_id,
                message: result_body,
                ..
            }, ScenarioActionV2::BarrierText { .. }]
                if call_id == result_id && body == result_body
        ) || matches!(
            message_lanes[0].actions.as_slice(),
            [ScenarioActionV2::MessageCall {
                call_id,
                message: body,
                ..
            }, ScenarioActionV2::MessageSenderResult {
                call_id: result_id,
                message: result_body,
                ..
            }]
                if call_id == result_id && body == result_body
        ));
    let gated_message_shape = gated_sender
        && matches!(
            message_lanes[1].actions.as_slice(),
            [ScenarioActionV2::BarrierText { .. } | ScenarioActionV2::HoldUntilCancel { .. }, ScenarioActionV2::MessageInboundAfterHeld {
                call_id: inbound_id,
                message: inbound_body,
                ..
            }]
                if matches!(
                    message_lanes[0].actions.first(),
                    Some(ScenarioActionV2::MessageCall {
                        call_id,
                        message,
                        ..
                    }) if call_id == inbound_id && message == inbound_body
                )
        );
    let provider_context_placement_shape = message_lanes.len() == 2
        && exact_provider_context_placement_shape(message_lanes[0], message_lanes[1]);
    if !message_lanes.is_empty()
        && (scenario.lanes.len() != 2
            || message_lanes.len() != 2
            || (!standard_message_shape
                && !gated_message_shape
                && !provider_context_placement_shape))
    {
        return Err(ClientError::handler(
            "message scenario requires one closed main call/result lane and one matching inbound lane",
        ));
    }
    if !provider_context_placement_shape
        && scenario.lanes.iter().any(|lane| {
            lane.actions
                .iter()
                .any(|action| matches!(action, ScenarioActionV2::BarrierParallelDummyTools { .. }))
        })
    {
        return Err(ClientError::handler(
            "parallel dummy-tool barriers require the closed provider-context placement scenario",
        ));
    }
    let typed_image_lanes = scenario
        .lanes
        .iter()
        .filter(|lane| {
            lane.actions.iter().any(|action| {
                matches!(
                    action,
                    ScenarioActionV2::TypedImageToolCall { .. }
                        | ScenarioActionV2::TypedImageToolResult { .. }
                        | ScenarioActionV2::TypedImageReplay { .. }
                )
            })
        })
        .collect::<Vec<_>>();
    if !typed_image_lanes.is_empty()
        && (scenario.lanes.len() != 1
            || typed_image_lanes.len() != 1
            || !matches!(
                typed_image_lanes[0].actions.as_slice(),
                [
                    ScenarioActionV2::TypedImageToolCall {
                        user_text: initial_user_text,
                        call_id,
                    },
                    ScenarioActionV2::TypedImageToolResult {
                        call_id: result_id,
                        response: live_response,
                    },
                    ScenarioActionV2::TypedImageReplay {
                        user_text: replay_user_text,
                        call_id: replay_id,
                        response: replay_response,
                    },
                ] if !initial_user_text.is_empty()
                    && initial_user_text.len() <= 4 * 1024
                    && !replay_user_text.is_empty()
                    && replay_user_text.len() <= 4 * 1024
                    && !call_id.is_empty()
                    && call_id.len() <= 256
                    && call_id == result_id
                    && call_id == replay_id
                    && !live_response.is_empty()
                    && live_response.len() <= 4 * 1024
                    && !replay_response.is_empty()
                    && replay_response.len() <= 4 * 1024
            ))
    {
        return Err(ClientError::handler(
            "typed-image scenario requires one bounded call/result/replay lane",
        ));
    }
    let output_length_lanes = scenario
        .lanes
        .iter()
        .filter(|lane| {
            lane.actions.iter().any(|action| {
                matches!(
                    action,
                    ScenarioActionV2::OutputLengthReasoning { .. }
                        | ScenarioActionV2::OutputLengthContinuation { .. }
                )
            })
        })
        .collect::<Vec<_>>();
    if !output_length_lanes.is_empty()
        && (scenario.lanes.len() != 1
            || output_length_lanes.len() != 1
            || !matches!(
                output_length_lanes[0].actions.as_slice(),
                [
                    ScenarioActionV2::OutputLengthReasoning {
                        user_text,
                        reasoning,
                        report_usage,
                    },
                    ScenarioActionV2::OutputLengthContinuation {
                        user_text: next_user,
                        reasoning: next_reasoning,
                        response,
                        report_usage: next_report_usage,
                    },
                ] if user_text == next_user
                    && reasoning == next_reasoning
                    && report_usage == next_report_usage
                    && !response.is_empty()
            ))
    {
        return Err(ClientError::handler(
            "output-length scenario requires one closed matching reasoning/continuation lane",
        ));
    }
    if 1 < dummy_call_ids.len()
        && (dummy_call_ids.len() != 2
            || scenario.lanes.len() != 1
            || !is_disconnect_repair_then_success(&scenario.lanes[0].actions))
    {
        return Err(ClientError::handler(
            "two dummy pairs require exact call/repair/call/success lifecycle order",
        ));
    }
    if barriers
        .values()
        .any(|(participants, lanes)| *participants != lanes.len())
    {
        return Err(ClientError::handler(
            "barrier action count must equal participants",
        ));
    }
    if !gated_message_shape
        && !provider_context_placement_shape
        && scenario.lanes.iter().any(|lane| {
            lane.actions.len() != 1
                && lane.actions.iter().any(|action| {
                    matches!(
                        action,
                        ScenarioActionV2::BarrierText { .. }
                            | ScenarioActionV2::BarrierParallelDummyTools { .. }
                    )
                })
        })
    {
        return Err(ClientError::handler(
            "barriers may share a lane only in a closed message scenario",
        ));
    }
    Ok(())
}

fn validate_shell_stream_shape(scenario: &ScenarioV2) -> ClientResult<()> {
    if !scenario
        .lanes
        .iter()
        .flat_map(|lane| &lane.actions)
        .any(|action| matches!(action, ScenarioActionV2::CoreShellStream { .. }))
    {
        return Ok(());
    }
    let [lane] = scenario.lanes.as_slice() else {
        return Err(ClientError::handler("shell stream requires one lane"));
    };
    let steps = [
        ShellStreamStep::Start,
        ShellStreamStep::Wait,
        ShellStreamStep::Cancel,
        ShellStreamStep::Receipt,
        ShellStreamStep::Finished,
    ];
    let Some(ScenarioActionV2::CoreShellStream {
        user_text,
        probe_executable,
        ..
    }) = lane.actions.first()
    else {
        return Err(ClientError::handler(
            "shell stream must start with its probe",
        ));
    };
    if lane.actions.len() != steps.len()
        || !probe_executable.is_absolute()
        || lane.actions.iter().zip(steps).any(|(action, expected)| {
            !matches!(action, ScenarioActionV2::CoreShellStream {
                user_text: text, probe_executable: probe, step
            } if text == user_text && probe == probe_executable && *step == expected)
        })
    {
        return Err(ClientError::handler(
            "shell stream requires the fixed five-step sequence",
        ));
    }
    Ok(())
}

fn validate_parallel_shell_shape(scenario: &ScenarioV2) -> ClientResult<()> {
    let has_parallel = scenario.lanes.iter().any(|lane| {
        lane.actions.iter().any(|action| {
            matches!(
                action,
                ScenarioActionV2::CoreShellParallelCalls { .. }
                    | ScenarioActionV2::CoreShellParallelWaits { .. }
                    | ScenarioActionV2::CoreShellParallelResult { .. }
            )
        })
    });
    if !has_parallel {
        return Ok(());
    }
    let [lane] = scenario.lanes.as_slice() else {
        return Err(ClientError::handler(
            "parallel shell scenario must contain exactly one lane",
        ));
    };
    let [
        ScenarioActionV2::CoreShellParallelCalls {
            user_text: call_text,
            advertise_parallel: call_capability,
            call_ids,
            ..
        },
        ScenarioActionV2::CoreShellParallelWaits {
            user_text: wait_text,
            advertise_parallel: wait_capability,
            call_ids: waited_ids,
            wait_call_id,
        },
        ScenarioActionV2::CoreShellParallelResult {
            user_text: result_text,
            advertise_parallel: result_capability,
            call_ids: result_ids,
            wait_call_id: result_wait_id,
            ..
        },
    ] = lane.actions.as_slice()
    else {
        return Err(ClientError::handler(
            "parallel shell lane must contain calls, waits, and result only",
        ));
    };
    if call_text != wait_text
        || call_text != result_text
        || call_capability != wait_capability
        || call_capability != result_capability
        || call_ids != waited_ids
        || call_ids != result_ids
        || wait_call_id != result_wait_id
    {
        return Err(ClientError::handler(
            "parallel shell action correlation mismatch",
        ));
    }
    Ok(())
}

fn validate_wait_all_mixed_shape(scenario: &ScenarioV2) -> ClientResult<()> {
    let has_mixed = scenario.lanes.iter().any(|lane| {
        lane.actions.iter().any(|action| {
            matches!(
                action,
                ScenarioActionV2::WaitAllMixedCalls { .. }
                    | ScenarioActionV2::WaitAllMixedResult { .. }
            )
        })
    });
    if !has_mixed {
        return Ok(());
    }
    let [lane] = scenario.lanes.as_slice() else {
        return Err(ClientError::handler(
            "mixed wait-all scenario must contain exactly one lane",
        ));
    };
    let [
        ScenarioActionV2::WaitAllMixedCalls {
            user_text: call_text,
            wait_call_id,
            success_call_id,
            error_call_id,
            probe_executable,
        },
        ScenarioActionV2::WaitAllMixedResult {
            user_text: result_text,
            wait_call_id: result_wait,
            success_call_id: result_success,
            error_call_id: result_error,
            ..
        },
    ] = lane.actions.as_slice()
    else {
        return Err(ClientError::handler(
            "mixed wait-all lane must contain calls and result only",
        ));
    };
    let ids = [wait_call_id, success_call_id, error_call_id];
    if call_text != result_text
        || wait_call_id != result_wait
        || success_call_id != result_success
        || error_call_id != result_error
        || ids.iter().any(|id| id.is_empty() || id.len() > 256)
        || ids
            .iter()
            .collect::<path_std_collections::HashSet<_>>()
            .len()
            != ids.len()
        || !probe_executable.is_absolute()
        || probe_executable.as_os_str().as_encoded_bytes().len() > 4 * 1024
    {
        return Err(ClientError::handler(
            "mixed wait-all actions require matching text and three distinct bounded ids",
        ));
    }
    Ok(())
}

/// Validates one lane header before validating its individual closed actions.
fn validate_v2_lane_header(
    lane: &ScenarioLaneV2,
    ids: &mut path_std_collections::HashSet<String>,
) -> ClientResult<()> {
    if lane.ctx_id.is_empty() || lane.ctx_id.len() > 64 || !ids.insert(lane.ctx_id.to_owned()) {
        return Err(ClientError::handler(
            "lane ctx_id must be unique and contain 1..=64 bytes",
        ));
    }
    let limit = if lane.actions.iter().any(super::peer_fixture::is_peer_action)
        && lane.actions.iter().all(|a| {
            super::peer_fixture::is_peer_action(a) || matches!(a, ScenarioActionV2::Text { .. })
        }) {
        20
    } else if lane
        .actions
        .iter()
        .any(|action| matches!(action, ScenarioActionV2::CliReplyReminder { .. }))
        && lane.actions.iter().all(|action| {
            matches!(
                action,
                ScenarioActionV2::Text { .. }
                    | ScenarioActionV2::CliMessage { .. }
                    | ScenarioActionV2::CliReplyReminder { .. }
                    | ScenarioActionV2::CliResponseResult { .. }
            )
        })
    {
        // The CLI lane covers direct and reminded replies, timeout, and
        // disconnect.
        MAX_TURNS + 6
    } else {
        MAX_TURNS
    };
    if lane.actions.is_empty() || lane.actions.len() > limit {
        return Err(ClientError::handler(format!(
            "lane must contain 1..={limit} actions"
        )));
    }
    Ok(())
}

/// Validates one action while keeping each closed grammar family independently
/// readable.
#[allow(clippy::too_many_arguments)]
fn validate_v2_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
    lane_count: usize,
    dummy_call_ids: &mut path_std_collections::HashSet<String>,
    core_call_ids: &mut path_std_collections::HashSet<String>,
    agent_start_call_ids: &mut path_std_collections::HashSet<String>,
    agent_watch_call_ids: &mut path_std_collections::HashSet<String>,
    barriers: &mut HashMap<String, (usize, std::collections::HashSet<String>)>,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::PeerTool { .. } | ScenarioActionV2::PeerToolResult { .. } => {
            super::peer_fixture::validate(lane, action_index, action)
        }
        ScenarioActionV2::CliMessage {
            response, call_id, ..
        }
        | ScenarioActionV2::CliReplyReminder {
            response, call_id, ..
        } => {
            if matches!(action, ScenarioActionV2::CliReplyReminder { .. })
                && !matches!(
                    action_index
                        .checked_sub(1)
                        .and_then(|index| lane.actions.get(index)),
                    Some(ScenarioActionV2::CliMessage { response: None, .. })
                )
            {
                return Err(ClientError::handler(
                    "CLI reminder lacks an unanswered request",
                ));
            }
            if matches!(
                action,
                ScenarioActionV2::CliReplyReminder {
                    allow_expired: true,
                    ..
                }
            ) && (response.is_some()
                || !matches!(
                    lane.actions.get(action_index + 1),
                    Some(ScenarioActionV2::CliMessage { .. })
                ))
            {
                return Err(ClientError::handler(
                    "optional CLI reminder must have no reply and precede another CLI receipt",
                ));
            }
            if response.is_some()
                && !matches!(lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::CliResponseResult { call_id: next }) if next == call_id)
            {
                return Err(ClientError::handler(
                    "CLI reply requires its adjacent result",
                ));
            }
            Ok(())
        }
        ScenarioActionV2::CliResponseResult { call_id } => {
            if !action_index
                .checked_sub(1)
                .and_then(|previous| lane.actions.get(previous))
                .is_some_and(|action| {
                    matches!(action, ScenarioActionV2::CliMessage {
                    response: Some(_), call_id: prior, ..
                } | ScenarioActionV2::CliReplyReminder { response: Some(_), call_id: prior, .. } if prior == call_id)
                })
            {
                return Err(ClientError::handler("CLI reply result lacks its call"));
            }
            Ok(())
        }
        ScenarioActionV2::OutputLengthReasoning { .. }
        | ScenarioActionV2::OutputLengthContinuation { .. } => {
            validate_v2_output_action(lane, action_index, action)
        }
        ScenarioActionV2::DummyToolCall { .. }
        | ScenarioActionV2::DummyToolResult { .. }
        | ScenarioActionV2::DummyToolResultWithUsage { .. }
        | ScenarioActionV2::DummyToolRepair { .. } => {
            validate_v2_dummy_action(lane, action_index, action, dummy_call_ids)
        }
        ScenarioActionV2::MessageCall { .. }
        | ScenarioActionV2::MessageSenderResult { .. }
        | ScenarioActionV2::ProviderContextRawMessageCall { .. }
        | ScenarioActionV2::MessageInbound { .. }
        | ScenarioActionV2::MessageInboundAfterHeld { .. }
        | ScenarioActionV2::MessageAndRawInboundAfterHeld { .. }
        | ScenarioActionV2::MessageAndRawInboundAfterParallelTools { .. } => {
            validate_v2_message_action(lane, action_index, action)
        }
        ScenarioActionV2::AgentStartCall { .. }
        | ScenarioActionV2::AgentStartResult { .. }
        | ScenarioActionV2::AgentWatchCall { .. }
        | ScenarioActionV2::AgentWatchResult { .. } => validate_v2_agent_action(
            lane,
            action_index,
            action,
            agent_start_call_ids,
            agent_watch_call_ids,
        ),
        ScenarioActionV2::WatchNotifications { .. } => validate_v2_watch_action(action),
        ScenarioActionV2::ContextOverflow { .. }
        | ScenarioActionV2::ReactiveOpaqueCompaction { .. }
        | ScenarioActionV2::ReactiveCompactedOpaqueText { .. } => {
            validate_v2_context_action(lane, action_index, action)
        }
        ScenarioActionV2::CoreShellWorkdirCall { .. }
        | ScenarioActionV2::CoreShellResumeEditCall { .. }
        | ScenarioActionV2::CoreShellParallelCalls { .. }
        | ScenarioActionV2::CoreShellParallelWaits { .. }
        | ScenarioActionV2::CoreShellWorkdirResult { .. }
        | ScenarioActionV2::CoreShellCreateResult { .. }
        | ScenarioActionV2::CoreShellResumeEditResult { .. }
        | ScenarioActionV2::CoreShellParallelResult { .. } => {
            validate_v2_core_action(lane, action_index, action, core_call_ids)
        }
        ScenarioActionV2::HoldUntilCancel { .. }
        | ScenarioActionV2::StandaloneCompactionHold { .. }
        | ScenarioActionV2::BarrierText { .. }
        | ScenarioActionV2::BarrierParallelDummyTools { .. }
        | ScenarioActionV2::Error { .. }
        | ScenarioActionV2::Disconnect { .. }
        | ScenarioActionV2::StandaloneCompactionError { .. } => {
            validate_v2_misc_action(lane, action, lane_count, barriers)
        }
        _ => Ok(()),
    }
}
/// Validates the output subset of the closed version-two action grammar.
fn validate_v2_output_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::OutputLengthReasoning {
            user_text,
            reasoning,
            ..
        } if user_text.is_empty()
            || 4 * 1024 < user_text.len()
            || reasoning.is_empty()
            || 4 * 1024 < reasoning.len()
            || !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::OutputLengthContinuation {
                    user_text: next_user,
                    reasoning: next_reasoning,
                    ..
                }) if next_user == user_text && next_reasoning == reasoning
            ) =>
        {
            return Err(ClientError::handler(
                "output-length reasoning must have bounded text and one adjacent matching continuation",
            ));
        }
        ScenarioActionV2::OutputLengthContinuation {
            user_text,
            reasoning,
            response,
            ..
        } if user_text.is_empty()
            || 4 * 1024 < user_text.len()
            || reasoning.is_empty()
            || 4 * 1024 < reasoning.len()
            || response.is_empty()
            || 4 * 1024 < response.len()
            || !matches!(
                action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
                Some(ScenarioActionV2::OutputLengthReasoning {
                    user_text: source_user,
                    reasoning: source_reasoning,
                    ..
                }) if source_user == user_text && source_reasoning == reasoning
            ) =>
        {
            return Err(ClientError::handler(
                "output-length continuation must be bounded and follow its matching reasoning terminal",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the dummy subset of the closed version-two action grammar.
fn validate_v2_dummy_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
    dummy_call_ids: &mut path_std_collections::HashSet<String>,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::DummyToolCall { call_id, .. }
            if !dummy_call_ids.insert(call_id.as_str().to_owned())
                || 2 < dummy_call_ids.len()
                || call_id.is_empty()
                || call_id.len() > 256
                || !matches!(
                    lane.actions.get(action_index + 1),
                     Some(ScenarioActionV2::DummyToolResult {
                         call_id: result_id,
                         ..
                     }) | Some(ScenarioActionV2::DummyToolResultWithUsage {
                         call_id: result_id,
                         ..
                     }) | Some(ScenarioActionV2::DummyToolRepair {
                        call_id: result_id,
                        ..
                    }) if result_id == call_id
                ) =>
        {
            return Err(ClientError::handler(
                "scenario requires exactly one unique bounded dummy call/result pair",
            ));
        }
        ScenarioActionV2::DummyToolResult { call_id, .. }
        | ScenarioActionV2::DummyToolResultWithUsage { call_id, .. }
            if call_id.is_empty()
                || call_id.len() > 256
                || !matches!(
                    action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
                    Some(ScenarioActionV2::DummyToolCall {
                        call_id: request_id,
                        ..
                    }) if request_id == call_id
                ) =>
        {
            return Err(ClientError::handler(
                "dummy tool result must have a 1..=256 byte id and matching prior call",
            ));
        }
        ScenarioActionV2::DummyToolRepair {
            call_id,
            diagnostic,
            ..
        } if call_id.is_empty()
            || call_id.len() > 256
            || diagnostic.is_empty()
            || diagnostic.len() > 512
            || !matches!(
                action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
                Some(ScenarioActionV2::DummyToolCall {
                    call_id: request_id,
                    ..
                }) if request_id == call_id
            ) =>
        {
            return Err(ClientError::handler(
                "dummy tool repair must be bounded and follow its matching call",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the message subset of the closed version-two action grammar.
fn validate_v2_message_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::MessageCall {
            call_id, message, ..
        } if call_id.is_empty()
            || call_id.len() > 256
            || message.is_empty()
            || 4 * 1024 < message.len()
            || !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::MessageSenderResult {
                    call_id: result_id,
                    message: result_message,
                    ..
                }) if result_id == call_id && result_message == message
            ) =>
        {
            return Err(ClientError::handler(
                "message call must have one bounded adjacent matching result",
            ));
        }
        ScenarioActionV2::MessageSenderResult {
            call_id, message, ..
        } if call_id.is_empty()
            || call_id.len() > 256
            || message.is_empty()
            || 4 * 1024 < message.len() =>
        {
            return Err(ClientError::handler(
                "message result fields must be bounded and nonempty",
            ));
        }
        ScenarioActionV2::ProviderContextRawMessageCall {
            call_id, raw_text, ..
        } if call_id.is_empty()
            || call_id.len() > 256
            || raw_text.is_empty()
            || 4 * 1024 < raw_text.len()
            || !matches!(
                lane.actions.get(action_index + 1),
                Some(
                    ScenarioActionV2::ProviderContextRawMessageResult {
                        call_id: result_id,
                        raw_text: result_text,
                        ..
                    }
                    | ScenarioActionV2::ProviderContextRawMessageResultOrBarrier {
                        call_id: result_id,
                        raw_text: result_text,
                        ..
                    },
                ) if result_id == call_id && result_text == raw_text
            ) =>
        {
            return Err(ClientError::handler(
                "raw message call must have one bounded adjacent matching result",
            ));
        }
        ScenarioActionV2::MessageInbound {
            call_id, message, ..
        }
        | ScenarioActionV2::MessageInboundAfterHeld {
            call_id, message, ..
        }
        | ScenarioActionV2::MessageAndRawInboundAfterHeld {
            call_id, message, ..
        }
        | ScenarioActionV2::MessageAndRawInboundAfterParallelTools {
            call_id, message, ..
        } if call_id.is_empty()
            || call_id.len() > 256
            || message.is_empty()
            || 4 * 1024 < message.len() =>
        {
            return Err(ClientError::handler(
                "message inbound fields must be bounded and nonempty",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the agent subset of the closed version-two action grammar.
fn validate_v2_agent_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
    agent_start_call_ids: &mut path_std_collections::HashSet<String>,
    agent_watch_call_ids: &mut path_std_collections::HashSet<String>,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::AgentStartCall {
            call_id,
            prompt,
            role,
            ..
        } if call_id.is_empty()
            || call_id.len() > 256
            || prompt.is_empty()
            || prompt.len() > 4 * 1024
            || role.is_empty()
            || role.len() > 256
            || !agent_start_call_ids.insert(call_id.as_str().to_owned())
            || agent_start_call_ids.len() > MAX_AGENT_START_PAIRS
            || !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::AgentStartResult {
                    call_id: result_id,
                    ..
                }) if result_id == call_id
            ) =>
        {
            return Err(ClientError::handler(
                "scenario allows at most two unique bounded adjacent agent_start call/result pairs",
            ));
        }
        ScenarioActionV2::AgentStartResult { call_id, .. }
            if call_id.is_empty()
                || call_id.len() > 256
                || !matches!(
                    action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
                    Some(ScenarioActionV2::AgentStartCall {
                        call_id: request_id,
                        ..
                    }) if request_id == call_id
                ) =>
        {
            return Err(ClientError::handler(
                "agent_start result must have a bounded matching prior call",
            ));
        }
        ScenarioActionV2::AgentWatchCall { call_id, .. }
            if call_id.is_empty()
                || call_id.len() > 256
                || !agent_watch_call_ids.insert(call_id.as_str().to_owned())
                || agent_watch_call_ids.len() > 1
                || !matches!(
                    lane.actions.get(action_index + 1),
                    Some(ScenarioActionV2::AgentWatchResult {
                        call_id: result_id,
                        ..
                    }) if result_id == call_id
                ) =>
        {
            return Err(ClientError::handler(
                "scenario requires exactly one unique bounded adjacent agent_watch call/result pair",
            ));
        }
        ScenarioActionV2::AgentWatchResult { call_id, .. }
            if call_id.is_empty()
                || call_id.len() > 256
                || !matches!(
                    action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
                    Some(ScenarioActionV2::AgentWatchCall {
                        call_id: request_id,
                        ..
                    }) if request_id == call_id
                ) =>
        {
            return Err(ClientError::handler(
                "agent_watch result must have a bounded matching prior call",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the watch subset of the closed version-two action grammar.
fn validate_v2_watch_action(action: &ScenarioActionV2) -> ClientResult<()> {
    use crate::WatchNotificationV2::{Prompt, Response};

    match action {
        ScenarioActionV2::WatchNotifications { notifications, .. }
            if notifications.is_empty()
                || notifications.len() > 4
                || notifications.iter().any(|notification| match notification {
                    Response { content } => content.is_empty() || content.len() > 4 * 1024,
                    Prompt => false,
                }) =>
        {
            return Err(ClientError::handler(
                "watch notification batches require 1..=4 bounded notifications",
            ));
        }
        ScenarioActionV2::WatchNotifications { notifications, .. }
            if notifications.contains(&Prompt)
                && !matches!(notifications.as_slice(), [Prompt, Response { .. }]) =>
        {
            return Err(ClientError::handler(
                "a pull-only watch notice must directly precede its sole response",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Routes each context-recovery action to its immediate-neighbor validator.
fn validate_v2_context_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::ContextOverflow { .. } => {
            validate_v2_context_overflow_action(lane, action_index, action)
        }
        ScenarioActionV2::ReactiveOpaqueCompaction { .. } => {
            validate_v2_reactive_opaque_compaction_action(lane, action_index, action)
        }
        ScenarioActionV2::ReactiveCompactedOpaqueText { .. } => {
            validate_v2_reactive_compacted_opaque_text_action(lane, action_index, action)
        }
        _ => Ok(()),
    }
}

/// Validates the context overflow branch of the closed context-recovery
/// grammar.
fn validate_v2_context_overflow_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::ContextOverflow {
            user_text,
            removed_user_text,
            removed_assistant_text,
            failure_kind,
        } if user_text.is_empty()
            || user_text.len() > 4 * 1024
            || removed_user_text.is_empty()
            || removed_user_text.len() > 4 * 1024
            || removed_assistant_text.is_empty()
            || removed_assistant_text.len() > 4 * 1024
            || *failure_kind != ProviderFailureKind::ContextWindowExceeded
            || !matches!(
                action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
                Some(ScenarioActionV2::Text {
                    user_text: prior_user_text,
                    response: prior_response,
                }) if prior_user_text == removed_user_text
                    && prior_response == removed_assistant_text
            )
            || !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::ReactiveOpaqueCompaction {
                    removed_user_text: reactive_removed,
                    removed_assistant_text: reactive_response,
                    overflow_user_text,
                }) if reactive_removed == removed_user_text
                    && reactive_response == removed_assistant_text
                    && overflow_user_text == user_text
            ) =>
        {
            return Err(ClientError::handler(
                "context overflow must be bounded, canonical, and immediately start reactive opaque compaction",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the reactive opaque compaction branch of the closed
/// context-recovery grammar.
fn validate_v2_reactive_opaque_compaction_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::ReactiveOpaqueCompaction {
            removed_user_text,
            removed_assistant_text,
            overflow_user_text,
        } if removed_user_text.is_empty()
            || removed_user_text.len() > 4 * 1024
            || removed_assistant_text.is_empty()
            || removed_assistant_text.len() > 4 * 1024
            || overflow_user_text.is_empty()
            || overflow_user_text.len() > 4 * 1024
            || !matches!(
            action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
            Some(ScenarioActionV2::ContextOverflow {
                removed_user_text: overflow_removed,
                removed_assistant_text: overflow_response,
                user_text,
                ..
            }) if overflow_removed == removed_user_text
                && overflow_response == removed_assistant_text
                && user_text == overflow_user_text
            )
            || !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::ReactiveCompactedOpaqueText {
                    removed_user_text: continued_removed,
                    removed_assistant_text: continued_response,
                    overflow_user_text: continued_overflow,
                    response: _,
                }) if continued_removed == removed_user_text
                    && continued_response == removed_assistant_text
                    && continued_overflow == overflow_user_text
            ) =>
        {
            return Err(ClientError::handler(
                "reactive opaque compaction must uniquely follow its overflow and precede its continuation",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the reactive compacted opaque text branch of the closed
/// context-recovery grammar.
fn validate_v2_reactive_compacted_opaque_text_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::ReactiveCompactedOpaqueText {
            removed_user_text,
            removed_assistant_text,
            overflow_user_text,
            response,
        } if removed_user_text.is_empty()
            || removed_user_text.len() > 4 * 1024
            || removed_assistant_text.is_empty()
            || removed_assistant_text.len() > 4 * 1024
            || overflow_user_text.is_empty()
            || overflow_user_text.len() > 4 * 1024
            || response.is_empty()
            || response.len() > 4 * 1024
            || !matches!(
                action_index.checked_sub(1).and_then(|index| lane.actions.get(index)),
                Some(ScenarioActionV2::ReactiveOpaqueCompaction {
                    removed_user_text: compacted_removed,
                    removed_assistant_text: compacted_response,
                    overflow_user_text: compacted_overflow,
                }) if compacted_removed == removed_user_text
                    && compacted_response == removed_assistant_text
                    && compacted_overflow == overflow_user_text
            ) =>
        {
            return Err(ClientError::handler(
                "reactive continuation must be bounded and immediately follow its matching compaction",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the core subset of the closed version-two action grammar.
fn validate_v2_core_action(
    lane: &ScenarioLaneV2,
    action_index: usize,
    action: &ScenarioActionV2,
    core_call_ids: &mut path_std_collections::HashSet<String>,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::CoreShellWorkdirCall { call_id, .. }
        | ScenarioActionV2::CoreShellResumeEditCall { call_id, .. }
            if call_id.is_empty()
                || call_id.len() > 256
                || !core_call_ids.insert(call_id.as_str().to_owned()) =>
        {
            return Err(ClientError::handler(
                "core-shell call ids must be unique and bounded",
            ));
        }
        ScenarioActionV2::CoreShellWorkdirCall { call_id, .. }
            if !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::CoreShellWorkdirResult {
                    call_id: result_id,
                    ..
                }) if result_id == call_id
            ) =>
        {
            return Err(ClientError::handler(
                "workdir call must precede its matching result",
            ));
        }
        ScenarioActionV2::CoreShellResumeEditCall { call_id, .. }
            if !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::CoreShellResumeEditResult {
                    call_id: result_id,
                    ..
                }) if result_id == call_id
            ) =>
        {
            return Err(ClientError::handler(
                "resume edit call must precede its matching result",
            ));
        }
        ScenarioActionV2::CoreShellWorkdirResult {
            call_id,
            edit_call_id,
            nonce,
            ..
        } if !matches!(action_index.checked_sub(1).and_then(|i| lane.actions.get(i)),
                Some(ScenarioActionV2::CoreShellWorkdirCall { call_id: prior, .. }) if prior == call_id)
            || edit_call_id.is_empty()
            || edit_call_id.len() > 256
            || !core_call_ids.insert(edit_call_id.as_str().to_owned())
            || nonce.is_empty()
            || nonce.len() > 128 =>
        {
            return Err(ClientError::handler("workdir result must follow its call"));
        }
        ScenarioActionV2::CoreShellWorkdirResult { edit_call_id, .. }
            if !matches!(
                lane.actions.get(action_index + 1),
                Some(ScenarioActionV2::CoreShellCreateResult {
                    call_id: result_id,
                    ..
                }) if result_id == edit_call_id
            ) =>
        {
            return Err(ClientError::handler(
                "workdir result must precede its matching create result",
            ));
        }
        ScenarioActionV2::CoreShellCreateResult { call_id, .. }
            if !matches!(action_index.checked_sub(1).and_then(|i| lane.actions.get(i)),
                Some(ScenarioActionV2::CoreShellWorkdirResult { edit_call_id: prior, .. }) if prior == call_id) =>
        {
            return Err(ClientError::handler("create result must follow its call"));
        }
        ScenarioActionV2::CoreShellResumeEditResult { call_id, .. }
            if !matches!(action_index.checked_sub(1).and_then(|i| lane.actions.get(i)),
                Some(ScenarioActionV2::CoreShellResumeEditCall { call_id: prior, .. }) if prior == call_id) =>
        {
            return Err(ClientError::handler(
                "resume edit result must follow its call",
            ));
        }
        ScenarioActionV2::CoreShellParallelCalls {
            call_ids,
            probe_executable,
            ..
        } if call_ids.iter().any(|call_id| {
            call_id.is_empty()
                || call_id.len() > 256
                || !core_call_ids.insert(call_id.as_str().to_owned())
        }) || !probe_executable.is_absolute()
            || probe_executable.as_os_str().as_encoded_bytes().len() > 4 * 1024 =>
        {
            return Err(ClientError::handler(
                "parallel shell calls require four unique ids and an absolute probe_executable",
            ));
        }
        ScenarioActionV2::CoreShellParallelWaits {
            call_ids,
            wait_call_id,
            advertise_parallel,
            ..
        } if !matches!(
            action_index.checked_sub(1).and_then(|i| lane.actions.get(i)),
            Some(ScenarioActionV2::CoreShellParallelCalls {
                call_ids: prior,
                advertise_parallel: prior_capability,
                ..
            }) if prior == call_ids && prior_capability == advertise_parallel
        ) || wait_call_id.is_empty()
            || wait_call_id.len() > 256
            || !core_call_ids.insert(wait_call_id.as_str().to_owned()) =>
        {
            return Err(ClientError::handler(
                "parallel wait must follow its calls with one unique id",
            ));
        }
        ScenarioActionV2::CoreShellParallelResult {
            call_ids,
            wait_call_id,
            advertise_parallel,
            ..
        } if !matches!(
            action_index.checked_sub(1).and_then(|i| lane.actions.get(i)),
                Some(ScenarioActionV2::CoreShellParallelWaits {
                    call_ids: prior,
                    wait_call_id: prior_wait,
                    advertise_parallel: prior_capability,
                    ..
                }) if prior == call_ids
                    && prior_wait == wait_call_id
                    && prior_capability == advertise_parallel
        ) =>
        {
            return Err(ClientError::handler(
                "parallel shell result must follow its matching calls",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Validates the misc subset of the closed version-two action grammar.
fn validate_v2_misc_action(
    lane: &ScenarioLaneV2,
    action: &ScenarioActionV2,
    lane_count: usize,
    barriers: &mut HashMap<String, (usize, std::collections::HashSet<String>)>,
) -> ClientResult<()> {
    match action {
        ScenarioActionV2::HoldUntilCancel { timeout_ms, .. }
        | ScenarioActionV2::StandaloneCompactionHold { timeout_ms }
            if !(100..=10_000).contains(timeout_ms) =>
        {
            return Err(ClientError::handler(
                "hold timeout_ms must be in 100..=10000",
            ));
        }
        ScenarioActionV2::BarrierText {
            barrier,
            participants,
            ..
        }
        | ScenarioActionV2::BarrierParallelDummyTools {
            barrier,
            participants,
            ..
        } if barrier.is_empty()
            || barrier.len() > 64
            || !(2..=lane_count).contains(participants) =>
        {
            return Err(ClientError::handler(
                "a bounded barrier must name 2..=lane-count participants",
            ));
        }
        ScenarioActionV2::BarrierText {
            barrier,
            participants,
            ..
        }
        | ScenarioActionV2::BarrierParallelDummyTools {
            barrier,
            participants,
            ..
        } => {
            let entry = barriers
                .entry(barrier.to_owned())
                .or_insert_with(|| (*participants, path_std_collections::HashSet::new()));
            if entry.0 != *participants {
                return Err(ClientError::handler(
                    "barrier participant counts must agree",
                ));
            }
            if !entry.1.insert(lane.ctx_id.to_owned()) {
                return Err(ClientError::handler(
                    "a barrier may appear at most once per lane",
                ));
            }
        }
        ScenarioActionV2::Error { error, .. }
        | ScenarioActionV2::Disconnect { reason: error, .. }
        | ScenarioActionV2::StandaloneCompactionError {
            failure_kind: _,
            error,
        } if error.is_empty() || error.len() > 256 => {
            return Err(ClientError::handler(
                "synthetic diagnostic must contain 1..=256 bytes",
            ));
        }
        _ => {}
    }
    Ok(())
}

fn exact_provider_context_placement_shape(
    sender: &ScenarioLaneV2,
    target: &ScenarioLaneV2,
) -> bool {
    let sender_fields = match sender.actions.as_slice() {
        [
            ScenarioActionV2::MessageCall {
                call_id, message, ..
            },
            ScenarioActionV2::MessageSenderResult {
                call_id: result_id,
                message: result_message,
                ..
            },
            ScenarioActionV2::ProviderContextRawMessageCall {
                user_text: raw_user_text,
                call_id: raw_call_id,
                raw_text,
                ..
            },
            ScenarioActionV2::ProviderContextRawMessageResultOrBarrier {
                call_id: raw_result_id,
                raw_text: result_raw_text,
                prior_user_text,
                release_user_text,
                barrier: coalesced_barrier,
                participants: coalesced_participants,
                barrier_response,
                ..
            },
            ScenarioActionV2::BarrierText {
                user_text: release_text,
                barrier,
                participants,
                response: release_response,
                ..
            },
        ] if call_id == result_id
            && message == result_message
            && raw_call_id == raw_result_id
            && raw_text == result_raw_text
            && raw_user_text == prior_user_text
            && release_user_text == release_text
            && coalesced_barrier == barrier
            && coalesced_participants == participants
            && barrier_response == release_response
            && *participants == 2 =>
        {
            (call_id, message, raw_text, barrier)
        }
        _ => return false,
    };
    let (sender_call_id, sender_message, sender_raw_text, sender_barrier) = sender_fields;
    match target.actions.as_slice() {
        [
            ScenarioActionV2::BarrierText {
                user_text,
                barrier,
                participants,
                ..
            },
            ScenarioActionV2::MessageAndRawInboundAfterHeld {
                call_id,
                message,
                raw_text,
                held_user_text,
                ..
            },
        ] => {
            *participants == 2
                && call_id == sender_call_id
                && message == sender_message
                && raw_text == sender_raw_text
                && barrier == sender_barrier
                && held_user_text == user_text
        }
        [
            ScenarioActionV2::BarrierParallelDummyTools {
                user_text,
                barrier,
                participants,
                tool_call_ids,
            },
            ScenarioActionV2::MessageAndRawInboundAfterParallelTools {
                call_id,
                message,
                raw_text,
                held_user_text,
                tool_call_ids: result_tool_call_ids,
                ..
            },
        ] => {
            *participants == 2
                && tool_call_ids.len() == 2
                && tool_call_ids[0] != tool_call_ids[1]
                && tool_call_ids
                    .iter()
                    .all(|call_id| !call_id.is_empty() && call_id.len() <= 256)
                && tool_call_ids == result_tool_call_ids
                && call_id == sender_call_id
                && message == sender_message
                && raw_text == sender_raw_text
                && barrier == sender_barrier
                && held_user_text == user_text
        }
        _ => false,
    }
}

/// Matches the sole two-pair dummy lifecycle used to prove one live extension
/// disconnect, provider repair, replacement readiness, and later success.
fn is_disconnect_repair_then_success(actions: &[ScenarioActionV2]) -> bool {
    matches!(
        actions,
        [
            ScenarioActionV2::DummyToolCall {
                call_id: first_call, ..
            },
            ScenarioActionV2::DummyToolRepair {
                call_id: first_repair, ..
            },
            ScenarioActionV2::DummyToolCall {
                call_id: second_call, ..
            },
            ScenarioActionV2::DummyToolResult {
                call_id: second_result, ..
            },
        ] if first_call == first_repair
            && second_call == second_result
            && first_call != second_call
    )
}
