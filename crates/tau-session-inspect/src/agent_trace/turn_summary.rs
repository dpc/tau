//! A bounded, occurrence-authorized outer-turn log for model callers.

mod journal;
mod reported;
#[cfg(test)]
mod tests;
mod trigger;

use std::collections::{HashSet, VecDeque};
use std::path::Path;

use tau_config::settings::AgentTraceExportPolicy;
use tau_core::{AgentJournalSnapshot, PersistedAgentEvent, read_agent_creation_record};
use tau_proto::{AgentCreator, AgentId, Event, SessionId};

use super::scoped::{stamped_authority, unavailable};
use crate::InspectError;

/// Summarize the root and authorized local descendants in timestamp order. The
/// caller supplies candidate edges, never authority to read a child's history.
pub fn scoped_turn_summary(
    dir: &Path,
    root: &AgentId,
    caller: &SessionId,
    policy: &AgentTraceExportPolicy,
    qualifier: Option<&SessionId>,
    edges: &[(AgentId, AgentId)],
) -> Result<String, InspectError> {
    if edges.len() > 32 {
        return Err(unavailable());
    }
    let scope = Scope {
        caller,
        policy,
        qualifier,
    };
    let mut remaining = 128 * 1024 * 1024;
    let mut agents = HashSet::new();
    let mut logs = vec![];
    for (parent, id) in std::iter::once((None, root)).chain(edges.iter().map(|(p, c)| (Some(p), c)))
    {
        if let Some(p) = parent
            && (!agents.contains(p)
                || agents.contains(id)
                || !read_agent_creation_record(dir, id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| scope.edge(&r, p, id)))
        {
            continue;
        }
        let snapshot = AgentJournalSnapshot::capture_bounded(dir, id.clone(), remaining)?;
        let mut reader = snapshot.records(id)?;
        let mut journal = journal::Journal::new(id)?;
        for record in &mut reader {
            let record = record?;
            if record.seq.get() == 0 && parent.is_some_and(|p| !scope.edge(&record, p, id)) {
                return Err(unavailable());
            }
            journal.observe(&scope, &record)?;
        }
        remaining -= reader.consumed_bytes();
        if !journal.authorized {
            if parent.is_none() {
                return Err(unavailable());
            }
            continue;
        }
        agents.insert(id.clone());
        logs.push(journal.lines());
    }
    Ok(merge(logs))
}

struct Scope<'a> {
    caller: &'a SessionId,
    policy: &'a AgentTraceExportPolicy,
    qualifier: Option<&'a SessionId>,
}
impl Scope<'_> {
    fn matches_session(&self, record: &PersistedAgentEvent) -> bool {
        self.qualifier.is_none_or(|q| {
            record
                .trace_origin
                .as_ref()
                .map(|o| &o.session_id)
                .or(match &record.event {
                    Event::AgentPromptStarted(v) => Some(&v.session_id),
                    Event::AgentOuterTurnStarted(v) => Some(&v.session_id),
                    Event::AgentOuterTurnFinished(v) => Some(&v.session_id),
                    _ => None,
                })
                == Some(q)
        })
    }
    fn stamped(&self, r: &PersistedAgentEvent) -> bool {
        self.matches_session(r) && stamped_authority(r, self.caller, self.policy) == Some(true)
    }
    fn edge(&self, r: &PersistedAgentEvent, parent: &AgentId, child: &AgentId) -> bool {
        let Event::AgentStarted(v) = &r.event else {
            return false;
        };
        let Some(AgentCreator::Agent {
            session_id,
            agent_id,
        }) = &v.creator
        else {
            return false;
        };
        &v.agent_id == child
            && agent_id == parent
            && session_id == self.caller
            && r.trace_origin
                .as_ref()
                .is_some_and(|o| &o.session_id == session_id)
            && self.stamped(r)
    }
}

type Lines = VecDeque<(u64, String)>;

/// Merge journal-ordered streams: a regressing or unknown clock must never put
/// a finish ahead of its own start. Retain the most recent complete lines.
fn merge(mut streams: Vec<Lines>) -> String {
    let mut out = VecDeque::new();
    let mut bytes = 0;
    let mut truncated = false;
    while let Some(stream) = streams
        .iter_mut()
        .filter(|s| !s.is_empty())
        .min_by_key(|s| s[0].0)
    {
        let (at, line) = stream.pop_front().expect("nonempty");
        let line = format!("{} {line}\n", timestamp(at));
        bytes += line.len();
        out.push_back(line);
        while bytes > 24 * 1024 || out.len() > 128 {
            bytes -= out.pop_front().expect("over budget").len();
            truncated = true;
        }
    }
    if truncated {
        out.push_front("[earlier lines omitted]\n".into());
    }
    if out.is_empty() {
        return "No authorized outer-turn boundaries recorded.".into();
    }
    out.into_iter().collect()
}

fn timestamp(at: u64) -> String {
    if at != 0
        && let Ok(t) = time::OffsetDateTime::from_unix_timestamp((at / 1_000_000) as i64)
    {
        format!(
            "{:02}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            t.year() % 100,
            t.month() as u8,
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        )
    } else {
        "unknown-time".into()
    }
}
