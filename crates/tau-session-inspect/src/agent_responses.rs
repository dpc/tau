//! Selectable assistant replies, including replies to delegated prompts.

use std::collections::HashMap;
use std::path::Path;

use tau_core::PersistedAgentEvent;
use tau_proto::{AgentId, Event};

use crate::InspectError;
use crate::agent_chat::{load_chat_records, replay_chat_tree, visible_assistant_text};

/// Visible assistant replies on an agent's selected durable branch.
pub struct AgentResponses {
    /// Owner of the journal; event sequences are scoped to this agent.
    pub agent_id: AgentId,
    /// Branch-ordered pairs of durable event sequence and visible text.
    responses: Vec<(u64, String)>,
}

impl AgentResponses {
    /// Iterates over selectable replies in newest-relative index order.
    pub fn newest_first(&self) -> impl Iterator<Item = (u64, &str)> {
        self.responses
            .iter()
            .rev()
            .map(|(seq, text)| (*seq, text.as_str()))
    }
}

/// Loads visible assistant replies for prompt editing and clipboard export.
pub fn load_agent_responses(
    agents_dir: &Path,
    agent_id: &AgentId,
) -> Result<AgentResponses, InspectError> {
    let records = load_chat_records(agents_dir, agent_id)?;
    project_agent_responses(agent_id, &records)
}

/// Projects complete assistant messages regardless of prompt origin.
pub(crate) fn project_agent_responses(
    agent_id: &AgentId,
    records: &[PersistedAgentEvent],
) -> Result<AgentResponses, InspectError> {
    let tree = replay_chat_tree(agent_id, records)?;
    let response_seqs = records
        .iter()
        .filter(|record| {
            matches!(
                record.event,
                Event::ProviderResponseFinished(_) | Event::AgentExecFinal(_)
            )
        })
        .filter_map(|record| {
            let node_id = tree.assistant_response_node_for_durable_event_seq(record.seq)?;
            Some((node_id, record.seq.get()))
        })
        .collect::<HashMap<_, _>>();
    let responses = tree
        .branch_node_ids_from(tree.head())
        .into_iter()
        .filter_map(|node_id| {
            let seq = *response_seqs.get(&node_id)?;
            let text = visible_assistant_text(&tree.node(node_id)?.entry)?;
            Some((seq, text))
        })
        .collect();
    Ok(AgentResponses {
        agent_id: agent_id.clone(),
        responses,
    })
}
