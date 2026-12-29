//! One outer_turn_finished decision. Enumerate refusal subsets of terminal,
//! finish, protected start (or stale closure). A branch change can happen
//! once, at a pause *after* the decision exists. Progress after a rejected
//! start means a new inference-boundary check, not just a publication drain.
//! The quiet provider exposes dispatch as AgentPromptCreated, not network I/O.

//! T = canonical terminal; F = outer finish; S = protected start;
//! P = materialized compact prompt; X = stale closure; I = interrupted.
//! Sensitivity check: skipping the finish_committed automatic repair in
//! session_runtime leaves TF instead of TFSP at the post-finish restart
//! boundary.

use tau_core::{PersistedAgentEvent, StandaloneCompactionRecovery};
use tau_proto::{AgentHead, StandaloneCompactionFailureReason};

use super::*;
use crate::agent::OuterTurnRuntimeState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Branch {
    Same,
    Descendant,
    Sibling,
}

/// Freeze the input identities before any terminal preparation.
struct Turn {
    /// Journal owner.
    agent: tau_proto::AgentId,
    /// Owned by the initial prompt even after a tool round.
    outer: tau_proto::AgentOuterTurnId,
    /// Final ordinary inference.
    prompt: tau_proto::AgentPromptId,
    /// Cancellations append no assistant node.
    parent: AgentHead,
    /// Cancel a genuine transport retry rather than answer.
    canceled: bool,
    /// First unallocated identity before terminal preparation.
    next: u64,
    /// Skip setup (including any earlier provider usage or tool round).
    base: usize,
    /// Initial provider sends before submitting the terminal.
    sent: usize,
}

fn sends(h: &Harness) -> Vec<tau_proto::AgentPromptId> {
    event_log_events(h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentPromptCreated(p) => Some(p.agent_prompt_id),
            _ => None,
        })
        .collect()
}

fn usage() -> tau_proto::ProviderTokenUsage {
    tau_proto::ProviderTokenUsage {
        prompt_sent_tokens: 250,
        response_received_tokens: 1,
        ..Default::default()
    }
}

fn setup(state: &Path, post_tool: bool, canceled: bool) -> (Harness, AgentId, Turn) {
    let prior = canceled && !post_tool;
    let (mut h, cid) =
        super::compaction_automatic_reservations::reservation_fixture(state, prior, 100);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("decision".to_owned()))
        .expect("dispatch");
    let initial = read_nth_prompt_created(&h, usize::from(prior));
    let outer = tau_proto::AgentOuterTurnId::for_prompt(&initial.agent_prompt_id);
    let prompt = if post_tool {
        let mut response =
            provider_tool_response(&initial, "first", "self_info", CborValue::Map(Vec::new()));
        response.usage = Some(usage());
        h.handle_provider_response_finished(response).expect("tool");
        read_nth_prompt_created(&h, 1)
    } else {
        initial
    };
    if canceled {
        super::provider_retry::fail_transport(
            &mut h,
            prompt.agent_id.clone(),
            &prompt.agent_prompt_id,
        );
    }
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .compactions
        .clear();
    let turn = Turn {
        base: h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(prompt.agent_id.as_str())
            .expect("setup records")
            .len(),
        agent: prompt.agent_id,
        prompt: prompt.agent_prompt_id,
        parent: h.selected_head_for_agent(&cid).expect("selected parent"),
        outer,
        canceled,
        next: h.agent_runtime.agent_registry.agents[&cid]
            .dispatch
            .next_prompt_index,
        sent: sends(&h).len(),
    };
    (h, cid, turn)
}

impl Turn {
    fn submit(&self, h: &mut Harness, cid: &AgentId) {
        if self.canceled {
            assert!(h.cancel_provider_retry(cid, Some(&self.prompt)));
        } else {
            let mut response = provider_text_response(&self.prompt, self.agent.clone(), "done");
            response.usage = Some(usage());
            h.handle_provider_response_finished(response)
                .expect("finish");
        }
    }

    fn terminal(&self, event: &Event) -> tau_proto::AutomaticCompactionDecision {
        let decision = match event {
            Event::AgentPromptTerminated(t) if self.canceled => {
                assert_eq!(t.agent_prompt_id, self.prompt);
                assert_eq!(t.reason, tau_proto::AgentPromptTerminationReason::Canceled);
                &t.automatic_compaction_decision
            }
            Event::ProviderResponseFinished(r) if !self.canceled => {
                assert_eq!(r.agent_prompt_id, self.prompt);
                &r.automatic_compaction_decision
            }
            other => panic!("wrong terminal: {other:?}"),
        }
        .as_ref()
        .expect("terminal decision");
        assert_eq!(decision.outer_turn_id, self.outer);
        assert_eq!(decision.model.to_string(), "test/model");
        assert_eq!(decision.threshold, tau_proto::TokenCount::new(100));
        assert_eq!(
            decision.transaction_id.to_string(),
            format!("ct-{}", self.next)
        );
        decision.clone()
    }

    fn records(&self, h: &Harness) -> Vec<PersistedAgentEvent> {
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(self.agent.as_str())
            .expect("accepted records")
    }

    /// Accepted history is not necessarily written. Compare only identical
    /// cuts, never the repaired tree against its shorter crash prefix.
    fn replay(&self, tree: &AgentTree, records: &[PersistedAgentEvent]) {
        let cold = AgentTree::try_from_events(self.agent.clone(), records).expect("cold fold");
        assert_eq!(tree.head(), cold.head());
        let live = tree.active_provider_window(tree.head());
        let replay = cold.active_provider_window(cold.head());
        assert_eq!(live.transcript, replay.transcript);
        assert_eq!(live.replacement, replay.replacement);
        assert_eq!(
            tree.outer_turn_is_open(&self.outer),
            cold.outer_turn_is_open(&self.outer)
        );
        assert_eq!(
            tree.standalone_compaction_recovery(),
            cold.standalone_compaction_recovery()
        );
    }

    /// Only protocol facts count towards the expected word. No filtering
    /// by transaction or prompt: a second identity is also a duplicate.
    fn check(
        &self,
        h: &Harness,
        cid: &AgentId,
        word: &str,
        branch: Branch,
        resumed: bool,
    ) -> Vec<PersistedAgentEvent> {
        let records = self.records(h);
        let tree = agent_tree_for_conversation(h, cid);
        self.replay(tree, &records);
        assert_eq!(tree.outer_turn_is_open(&self.outer), !word.contains('F'));
        let cursor = tau_core::AgentStore::next_prompt_index_in(&records);
        assert_eq!(
            h.session_runtime
                .agent_store
                .loaded_next_prompt_index(&self.agent),
            Some(cursor)
        );
        self.check_history(
            tree,
            &records[self.base..],
            cursor,
            word,
            branch,
            &sends(h)[if resumed { 0 } else { self.sent }..],
        );
        assert_eq!(
            h.selected_head_for_agent(cid)
                .expect("runtime head")
                .as_option(),
            tree.head()
        );
        let pending = &h
            .prompt_coordination
            .prompt_runtime
            .pending_publish_completions;
        if word.is_empty() {
            self.terminal(
                &pending[cid]
                    .publication
                    .as_ref()
                    .expect("retained terminal")
                    .approved_event,
            );
        } else {
            assert!(pending.is_empty());
        }
        let turn = &h.agent_runtime.agent_registry.agents[cid].turn;
        assert_eq!(
            matches!(&turn.outer_turn, OuterTurnRuntimeState::FinishRetry(id) if id == &self.outer),
            word == "T"
        );
        records
    }

    fn check_history(
        &self,
        tree: &AgentTree,
        suffix: &[PersistedAgentEvent],
        cursor: u64,
        word: &str,
        branch: Branch,
        dispatched: &[tau_proto::AgentPromptId],
    ) {
        let mut actual = String::new();
        let mut recovery = None;
        let mut sent = Vec::new();
        let mut cut = self.parent;
        let mut start = None;
        for record in suffix {
            match &record.event {
                Event::ProviderResponseFinished(_) | Event::AgentPromptTerminated(_) => {
                    actual.push('T');
                    let decision = self.terminal(&record.event);
                    assert!(cursor > self.next);
                    if self.canceled {
                        assert_eq!(
                            record.parent,
                            tau_core::AgentEventParent::Under(
                                self.parent.as_option().expect("canceled at non-root")
                            )
                        );
                    } else {
                        cut = AgentHead::Node(
                            tree.assistant_response_node_for_durable_event_seq(record.seq)
                                .expect("assistant"),
                        );
                    }
                    recovery = Some(StandaloneCompactionRecovery::AwaitingAutomaticStart {
                        decision,
                        cut,
                        finish_committed: word.contains('F'),
                    });
                }
                Event::AgentOuterTurnFinished(f) => {
                    actual.push('F');
                    assert_eq!(f.outer_turn_id, self.outer);
                    assert_eq!(
                        f.automatic_compaction_decision
                            .as_ref()
                            .expect("decision reference")
                            .to_string(),
                        format!("ct-{}", self.next)
                    );
                }
                Event::AgentStandaloneCompactionStarted(s) => {
                    actual.push('S');
                    assert_eq!(s.transaction_id.to_string(), format!("ct-{}", self.next));
                    assert_eq!(
                        s.trigger,
                        tau_proto::StandaloneCompactionTrigger::AutomaticPolicy {
                            decision_id: s.transaction_id.clone()
                        }
                    );
                    assert_eq!(s.cut, cut);
                    assert_eq!(s.resume_through, tree.head().map(AgentHead::Node));
                    assert_eq!(s.model.to_string(), "test/model");
                    assert_eq!(tree.standalone_compaction_start(&s.transaction_id), Some(s));
                    recovery = Some(StandaloneCompactionRecovery::Interrupted(s.clone()));
                    start = Some(s);
                }
                Event::AgentPromptStarted(p) => {
                    actual.push('P');
                    assert_eq!(
                        p.agent_prompt_id,
                        start.expect("start before prompt").compact_prompt_id
                    );
                    sent.push(p.agent_prompt_id.clone());
                }
                Event::AgentStandaloneCompactionFailed(f) => {
                    assert_eq!(f.transaction_id.to_string(), format!("ct-{}", self.next));
                    assert_eq!(f.cut, cut);
                    if branch == Branch::Sibling {
                        assert_eq!(f.reason, StandaloneCompactionFailureReason::StaleBranch);
                        actual.push('X');
                        recovery = None;
                    } else {
                        assert_eq!(f.reason, StandaloneCompactionFailureReason::Interrupted);
                        actual.push('I');
                        recovery = Some(StandaloneCompactionRecovery::Blocked {
                            failed: f.clone(),
                            compact_prompt_id: start
                                .expect("interrupted start")
                                .compact_prompt_id
                                .clone(),
                        });
                    }
                }
                _ => {}
            }
        }
        assert_eq!(actual, word);
        assert_eq!(tree.standalone_compaction_recovery(), recovery);
        let selected = tree.head().map_or(AgentHead::Root, AgentHead::Node);
        assert_eq!(selected == cut, branch == Branch::Same);
        assert_eq!(
            tree.is_ancestor_head(cut, selected),
            branch != Branch::Sibling
        );
        assert_eq!(dispatched, sent);
    }
}

fn run(refused: u8, movement: Option<(usize, Branch)>, post_tool: bool, canceled: bool) {
    eprintln!(
        "refusals SFT={refused:03b} move={movement:?} post_tool={post_tool} canceled={canceled}"
    );
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path().join("state");
    let (mut h, cid, turn) = setup(&state, post_tool, canceled);
    let mut branch = Branch::Same;
    let mut paused = None;
    let mut incremental = agent_tree_for_conversation(&h, &cid).clone();
    let mut cuts = Vec::new();
    // A refusal stops after exactly `stop` accepted protocol facts.
    // Re-arm relative to the previous refusal; 3 is the final unimpeded drain.
    for stop in 0..=3 {
        if stop < 3 {
            if refused & (1 << stop) == 0 {
                continue;
            }
            h.session_runtime
                .persistence_owner
                .as_ref()
                .expect("persistence owner")
                .reject_admissions_after_for_test(stop - paused.unwrap_or(0), 1);
        }
        match paused {
            None => turn.submit(&mut h, &cid),
            Some(0) => h.retry_pending_agent_publish_completion(&cid),
            Some(1) => h.retry_pending_agent_publications(),
            Some(2) => {
                let head = h.selected_head_for_agent(&cid);
                let _ = h.arbitrate_inference_boundary(&cid, head);
            }
            _ => unreachable!(),
        }
        paused = Some(stop);
        let word = match stop {
            0 => "",
            1 => "T",
            2 => "TF",
            _ if branch == Branch::Sibling => "TFX",
            _ => "TFSP",
        };
        eprintln!("expect {word:?}");
        let records = turn.check(&h, &cid, word, branch, false);
        if let Some((pause, selection)) = movement
            && pause == stop
        {
            branch = selection;
            if branch == Branch::Sibling {
                h.publish_for_agent(
                    &cid,
                    Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
                        agent_id: turn.agent.clone(),
                        head: AgentHead::Root,
                    }),
                );
            }
            super::compaction::append_byte_fit_text(&mut h, &cid, "suffix".to_owned());
            turn.check(&h, &cid, word, branch, false);
        }
        if stop == 3 {
            for _ in 0..2 {
                h.retry_pending_agent_publications();
                turn.check(&h, &cid, word, branch, false);
            }
            if movement.is_none() && refused == 7 {
                // The harness can commit S and materialize P synchronously.
                // Stop a clone of its pre-terminal live tree at *every*
                // accepted record through S using core's incremental append.
                cuts.push(turn.base);
                for (index, record) in records.iter().enumerate().skip(turn.base) {
                    incremental
                        .apply_persisted_record(record)
                        .expect("append at cut");
                    turn.replay(&incremental, &records[..=index]);
                    cuts.push(index + 1);
                    if matches!(record.event, Event::AgentStandaloneCompactionStarted(_)) {
                        break;
                    }
                }
            }
        }
    }
    let records = turn.records(&h);
    h.shutdown().expect("shutdown");
    drop(h);
    if !cuts.is_empty() {
        restart(&state, &turn, &records, cuts);
    }
}

fn restart(state: &Path, turn: &Turn, records: &[PersistedAgentEvent], cuts: Vec<usize>) {
    assert_eq!(cuts.len(), 4);
    for (len, word) in cuts.into_iter().zip(["", "TFSP", "TFSP", "TFSI"]) {
        eprintln!("restart prefix={} expect {word:?}", len - turn.base);
        super::interrupted_inference::install_agent_crash_cut(
            state,
            turn.agent.as_str(),
            &records[..len],
        );
        let mut resumed =
            quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
                "s1",
                state,
                tau_proto::SessionStartReason::Resume,
                crate::HarnessStorageMode::Durable,
                None,
            )
            .expect("resume exact prefix");
        let cid = resumed
            .runtime_agent_id_for_target_agent(Some(turn.agent.as_str()))
            .expect("restored agent");
        resumed.retry_pending_agent_publications();
        assert_eq!(&turn.records(&resumed)[..len], &records[..len]);
        if word.is_empty() {
            // A cold ordinary inference may itself be interrupted and
            // retried. It cannot reconstruct the lost terminal decision.
            let repaired = turn.records(&resumed);
            let tree = agent_tree_for_conversation(&resumed, &cid);
            turn.replay(tree, &repaired);
            assert!(tree.standalone_compaction_recovery().is_none());
            assert!(
                resumed
                    .prompt_coordination
                    .prompt_runtime
                    .pending_publish_completions
                    .is_empty()
            );
            for record in &repaired[turn.base..] {
                match &record.event {
                    Event::ProviderResponseFinished(r) => {
                        assert!(r.automatic_compaction_decision.is_none())
                    }
                    Event::AgentPromptTerminated(t) => {
                        assert!(t.automatic_compaction_decision.is_none())
                    }
                    Event::AgentOuterTurnFinished(_)
                    | Event::AgentStandaloneCompactionStarted(_)
                    | Event::AgentStandaloneCompactionFailed(_) => {
                        panic!("unexpected repair: {:?}", record.event)
                    }
                    _ => {}
                }
            }
        } else {
            turn.check(&resumed, &cid, word, Branch::Same, true);
        }
        resumed.shutdown().expect("shutdown");
    }
}

#[test]
fn automatic_protocol_refusal_schedules() {
    let mut count = 0;
    for length in 0..=4 {
        for mask in 0..8u8 {
            if mask.count_ones() == length {
                run(mask, None, false, false);
                count += 1;
            }
            if mask.count_ones() + 1 == length {
                for pause in [1, 2] {
                    if mask & (1 << pause) != 0 {
                        for branch in [Branch::Descendant, Branch::Sibling] {
                            run(mask, Some((pause, branch)), false, false);
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(count, 8 + 2 * 4 * 2);
}

#[test]
fn automatic_protocol_terminal_controls() {
    for (post_tool, canceled) in [(true, false), (false, true), (true, true)] {
        run(7, None, post_tool, canceled);
    }
}
