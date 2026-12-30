//! Reduce one validated journal; retain labels and measurements, never prompt
//! or tool bodies.
use std::collections::{HashMap, HashSet};

use tau_core::{AgentTree, PersistedAgentEvent};
use tau_proto::{
    AgentId, AgentOuterTurnActivation, AgentOuterTurnId, AgentPromptId, ContextItem, Event,
};

use super::trigger::Triggers;
use super::{Lines, Scope, reported};
use crate::InspectError;
use crate::agent_trace::scoped::{select_record, unavailable};

#[derive(Default)]
struct Turn {
    start: Option<u64>,
    idle: Option<u64>,
    activation: Option<AgentOuterTurnActivation>,
    first_prompt: Option<AgentPromptId>,
    inner: u64,
    tools: u64,
    first_input: Option<u64>,
    last_input: Option<u64>,
    report: Option<String>,
}

pub(super) struct Journal<'a> {
    id: &'a AgentId,
    /// Used only for node identity and parent links, never for inherited
    /// content.
    tree: AgentTree,
    triggers: Triggers,
    checkpoints: HashMap<AgentPromptId, (tau_proto::AgentHead, tau_proto::AgentHead)>,
    admitted: HashSet<AgentPromptId>,
    prompts: HashMap<AgentPromptId, AgentOuterTurnId>,
    turns: HashMap<AgentOuterTurnId, Turn>,
    /// Journal-order render plan: timestamp, turn, is-start.
    boundaries: Vec<(u64, AgentOuterTurnId, bool)>,
    prior_finish: Option<u64>,
    pub(super) authorized: bool,
}

impl<'a> Journal<'a> {
    pub(super) fn new(id: &'a AgentId) -> Result<Self, InspectError> {
        Ok(Self {
            id,
            tree: AgentTree::try_from_events(id.clone(), &[]).map_err(|_| unavailable())?,
            triggers: Default::default(),
            checkpoints: Default::default(),
            admitted: Default::default(),
            prompts: Default::default(),
            turns: Default::default(),
            boundaries: vec![],
            prior_finish: None,
            authorized: false,
        })
    }
    pub(super) fn observe(
        &mut self,
        scope: &Scope<'_>,
        r: &PersistedAgentEvent,
    ) -> Result<(), InspectError> {
        self.tree
            .apply_persisted_record(r)
            .map_err(|_| unavailable())?;
        if scope.stamped(r) {
            self.triggers.observe(r, &self.tree);
            if let Event::AgentInferenceDispatchStarted(v) = &r.event
                && &v.agent_id == self.id
                && v.operation.is_inference()
            {
                self.checkpoints
                    .insert(v.agent_prompt_id.clone(), (v.through, v.activation_cut));
            }
        }
        let matched = scope.matches_session(r);
        if !matched && let Event::AgentPromptStarted(v) = &r.event {
            self.admitted.remove(&v.agent_prompt_id);
        }
        let selected =
            matched && select_record(r, self.id, scope.caller, scope.policy, &mut self.admitted);
        if !selected {
            if matches!(
                r.event,
                Event::AgentOuterTurnStarted(_) | Event::AgentOuterTurnFinished(_)
            ) {
                self.prior_finish = None;
            }
            return Ok(());
        }
        self.authorized = true;
        let at = r.recorded_at.get();
        match &r.event {
            Event::AgentOuterTurnStarted(v) => {
                let turn = self.turns.entry(v.outer_turn_id.clone()).or_default();
                turn.start = Some(at);
                turn.idle = elapsed(self.prior_finish.take(), at);
                turn.first_prompt = Some(v.agent_prompt_id.clone());
                turn.activation = Some(v.activation.clone());
                self.boundaries.push((at, v.outer_turn_id.clone(), true));
            }
            Event::AgentOuterTurnFinished(v) => {
                self.prior_finish = Some(at);
                self.turns.entry(v.outer_turn_id.clone()).or_default();
                self.boundaries.push((at, v.outer_turn_id.clone(), false));
            }
            Event::AgentPromptStarted(v) => {
                if let Some(id) = &v.outer_turn_id {
                    let turn = self.turns.entry(id.clone()).or_default();
                    turn.inner += 1;
                    turn.last_input = None;
                    self.prompts.insert(v.agent_prompt_id.clone(), id.clone());
                }
            }
            Event::ProviderResponseFinished(v) => {
                self.triggers
                    .declare_streamed(r.observation_id, &v.streamed_tool_items);
                if let Some(id) = self.prompts.remove(&v.agent_prompt_id)
                    && let Some(turn) = self.turns.get_mut(&id)
                {
                    turn.tools += v
                        .output_items
                        .iter()
                        .filter(|i| matches!(i, ContextItem::ToolCall(_)))
                        .count() as u64;
                    turn.last_input = v.usage.as_ref().map(|u| u.prompt_sent_tokens);
                    if turn.first_prompt.as_ref() == Some(&v.agent_prompt_id) {
                        turn.first_input = turn.last_input;
                    }
                    if let Some(report) =
                        reported::last_report(&v.output_items, &v.accepted_trailer_text)
                    {
                        turn.report = Some(report);
                    }
                }
            }
            _ => (),
        }
        Ok(())
    }
    pub(super) fn lines(mut self) -> Lines {
        self.triggers.resolve(&self.tree);
        self.boundaries
            .iter()
            .map(|(at, id, start)| {
                let at = *at;
                let t = &self.turns[id];
                let detail = if *start {
                    let trigger = self.trigger(t).unwrap_or_else(|| "unknown".into());
                    let idle = t
                        .idle
                        .map(|us| format!("; idle: {}", duration(us)))
                        .unwrap_or_default();
                    format!(
                        "start: {}; wake: {trigger}; ctx: {}{idle}",
                        self.id,
                        tokens(t.first_input)
                    )
                } else {
                    t.end_line(self.id, at)
                };
                (at, detail)
            })
            .collect()
    }
    fn trigger(&self, turn: &Turn) -> Option<String> {
        match turn.activation.as_ref()? {
            AgentOuterTurnActivation::External { .. } => Some("external activation".into()),
            AgentOuterTurnActivation::Journal { occurrence } => turn
                .first_prompt
                .as_ref()
                .and_then(|p| self.checkpoints.get(p))
                .and_then(|&(through, cut)| self.triggers.ranked(&self.tree, through, cut))
                .or_else(|| self.triggers.exact(*occurrence)),
        }
    }
}
impl Turn {
    fn end_line(&self, id: &AgentId, at: u64) -> String {
        let status = self.report.as_deref().unwrap_or("unknown");
        let wall = elapsed(self.start, at).map_or_else(|| "unknown".into(), duration);
        format!(
            "end: {id}; status: {status}; ctx: {}; tools: {}; turns: {}; wall: {wall}",
            tokens(self.last_input),
            self.tools,
            self.inner
        )
    }
}
fn elapsed(before: Option<u64>, at: u64) -> Option<u64> {
    at.checked_sub(before.filter(|&b| b != 0 && at != 0)?)
}
fn duration(us: u64) -> String {
    if us == 0 {
        "0s".into()
    } else if us < 1000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{}ms", us / 1000)
    } else {
        tau_proto::format_approximate_duration_secs(us / 1_000_000)
    }
}
fn tokens(n: Option<u64>) -> String {
    n.map_or_else(|| "unknown".into(), |v| v.to_string())
}
