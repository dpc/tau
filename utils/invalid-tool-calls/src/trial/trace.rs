use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::marker::CallRef;
use crate::source::{self, Source};

/// The existing saved trace projections produced by the parallel trial.
#[derive(Clone, Copy)]
pub(super) enum Evidence {
    Performance,
    Compact,
}

/// Minimal projection of an input row. Ignore bodies and display call IDs.
#[derive(Deserialize)]
struct Row {
    /// Trace row discriminator.
    record_type: String,
    /// Schema identity on the performance header.
    schema: Option<String>,
    /// Schema version on the performance header.
    schema_version: Option<u32>,
    /// Export root on the performance header.
    root_agent_id: Option<String>,
    /// Content indicator on the performance header.
    content_included: Option<bool>,
    /// Owning journal on a call or summary.
    agent_id: Option<String>,
    /// Stable call reference on call rows.
    call: Option<CallRef>,
    /// Canonical tool name; present on compact rows only.
    tool: Option<String>,
    /// Lifecycle or terminal status, depending on the trace.
    status: Option<String>,
    /// Selected terminal endpoint on a performance row.
    terminal_journal_seq: Option<u64>,
    /// Whether the compact terminal was resolved locally.
    terminal_resolution: Option<String>,
    /// Typed cause on a classified call; never contains the tool body.
    cause: Option<Cause>,
}

#[derive(Deserialize)]
struct Cause {
    /// Terminal cause discriminator; cancellation payload is unnecessary.
    kind: String,
}

/// A selected trial call, stripped of names, arguments and output.
pub(super) struct Call {
    /// What the trace establishes about the parent tool.
    pub(super) tool: Tool,
    /// Declared call status, or a fixed coverage label.
    pub(super) status: &'static str,
}

#[derive(Clone, Copy)]
pub(super) enum Tool {
    Exec,
    Other,
    Unknown,
}

/// Whether the input exists and provides valid call evidence.
#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Coverage {
    Input(Source),
    Evidence(Validation),
}

impl Default for Coverage {
    fn default() -> Self {
        Self::Input(Source::NotSelected)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Validation {
    Invalid,
    InvalidHeaderOrAgent,
    MissingOrDuplicateSummary,
    NoSelectedCalls,
}

#[derive(Default)]
pub(super) struct Trace {
    /// Trace file coverage (invalid files contribute no correlations).
    pub(super) source: Coverage,
    /// Selected calls by reference; `None` represents a duplicate.
    calls: BTreeMap<CallRef, Option<Call>>,
    /// References owned by a different agent in this export.
    foreign: BTreeSet<CallRef>,
}

impl Trace {
    /// Read a saved projection for the selected agent.
    pub(super) fn read(dir: &Path, agent: Option<&str>, kind: Evidence) -> Self {
        let Some(agent) = agent else {
            return Self::default();
        };
        let path = Path::new(match kind {
            Evidence::Performance => "accounting.jsonl",
            Evidence::Compact => "calls.jsonl",
        });
        let parsed = source::open(dir, path)
            .map_err(Coverage::Input)
            .and_then(|file| Self::parse(BufReader::new(file), agent, kind));
        parsed.unwrap_or_else(|source| Self {
            source,
            ..Self::default()
        })
    }

    fn parse(input: impl BufRead, agent: &str, kind: Evidence) -> Result<Self, Coverage> {
        let invalid = || Coverage::Evidence(Validation::Invalid);
        let mut output = Self {
            source: Coverage::Input(Source::Read),
            ..Self::default()
        };
        let mut summary = 0;
        for (i, line) in input.split(b'\n').enumerate() {
            let line = line.map_err(|_| Coverage::Input(Source::ReadError))?;
            let row: Row = serde_json::from_slice(&line).map_err(|_| invalid())?;
            if matches!(kind, Evidence::Performance) && i == 0 {
                if row.record_type != "header"
                    || row.schema.as_deref() != Some("tau.agent_performance")
                    || row.schema_version != Some(0)
                    || row.root_agent_id.as_deref() != Some(agent)
                    || row.content_included != Some(false)
                {
                    return Err(Coverage::Evidence(Validation::InvalidHeaderOrAgent));
                }
                continue;
            }
            if row.record_type == "agent_summary" && row.agent_id.as_deref() == Some(agent) {
                summary += 1;
            }
            let call_type = match kind {
                Evidence::Performance => "tool_call",
                Evidence::Compact => "call",
            };
            if row.record_type != call_type {
                if matches!(kind, Evidence::Compact) {
                    return Err(invalid());
                }
                continue;
            }
            let status = row.status(kind).ok_or_else(invalid)?;
            let tool = match (kind, row.tool.as_deref()) {
                (Evidence::Performance, _) => Tool::Unknown,
                (Evidence::Compact, Some("exec")) => Tool::Exec,
                (Evidence::Compact, Some(_)) => Tool::Other,
                (Evidence::Compact, None) => return Err(invalid()),
            };
            let call = row.call.ok_or_else(invalid)?;
            let owner = row
                .agent_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(invalid)?;
            if owner != agent {
                output.foreign.insert(call);
            } else {
                output
                    .calls
                    .entry(call)
                    .and_modify(|value| *value = None)
                    .or_insert(Some(Call { tool, status }));
            }
        }
        match kind {
            Evidence::Performance if summary != 1 => {
                return Err(Coverage::Evidence(Validation::MissingOrDuplicateSummary));
            }
            Evidence::Compact if output.calls.is_empty() => {
                output.source = Coverage::Evidence(Validation::NoSelectedCalls);
            }
            _ => {}
        }
        Ok(output)
    }

    /// Find the selected agent's call.
    pub(super) fn call(&self, call: &CallRef) -> Option<&Call> {
        self.calls.get(call).and_then(Option::as_ref)
    }

    /// Check whether the selected agent owns multiple rows with the same
    /// reference.
    pub(super) fn ambiguous(&self, call: &CallRef) -> bool {
        self.calls.get(call).is_some_and(Option::is_none)
    }

    /// Check whether this export also attributes the reference to another
    /// agent.
    pub(super) fn foreign(&self, call: &CallRef) -> bool {
        self.foreign.contains(call)
    }
}

impl Row {
    fn status(&self, kind: Evidence) -> Option<&'static str> {
        let status = self.status.as_deref()?;
        Some(match kind {
            Evidence::Compact => match (status, self.terminal_resolution.as_deref()) {
                ("ok", Some("resolved")) => "ok",
                ("error", Some("resolved")) => "error",
                ("cancelled", Some("resolved")) => "cancelled",
                ("incomplete", Some("resolved")) => "terminal_resolved_call_incomplete",
                ("incomplete", None | Some("source_not_selected")) => "terminal_unresolved",
                _ => return None,
            },
            Evidence::Performance => match status {
                "completed" if self.terminal_journal_seq.is_some() => {
                    match self.cause.as_ref().map(|cause| cause.kind.as_str()) {
                        Some("completed") => "ok",
                        Some("tool_error") => "error",
                        Some("cancellation") => "cancelled",
                        Some("provider_disconnected" | "lifecycle_teardown" | "restart_repair") => {
                            "terminal_resolved_call_incomplete"
                        }
                        _ => "terminal_present_tool_status_unknown",
                    }
                }
                "incomplete" | "source_not_selected" | "completed" => "terminal_unresolved",
                _ => return None,
            },
        })
    }
}
