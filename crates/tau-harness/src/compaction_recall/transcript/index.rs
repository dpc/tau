//! Optional TOON table. JSONL is authoritative; hints never replace evidence.
use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

/// Keep at most one compact row per event, not a second full transcript.
#[derive(Default, Serialize)]
pub(super) struct Index {
    /// Tabular array in event order.
    events: Vec<Row>,
    /// Most recent call line for each ID, for nonadjacent result hints.
    #[serde(skip)]
    calls: BTreeMap<String, usize>,
}

#[derive(Serialize)]
struct Row {
    /// One-based line in events.jsonl.
    i: usize,
    /// Journal node, not the position in this window.
    node: Option<u64>,
    /// Static semantic label.
    kind: String,
    /// Sender, phase, tool name or call line.
    tag: String,
    /// Short single-line search hint.
    preview: String,
}

impl Index {
    pub(super) fn push(&mut self, i: usize, event: &Value) {
        let kind = event["kind"].as_str().unwrap_or_default();
        let call = event["call"].as_str();
        let tag = match (kind, call) {
            ("tool-call", Some(id)) => {
                self.calls.insert(id.to_owned(), i);
                hint(event["name"].as_str().unwrap_or_default(), 48)
            }
            ("tool-result", Some(id)) => self
                .calls
                .get(id)
                .map(|n| format!("@{n}"))
                .unwrap_or_default(),
            _ => hint(
                event["from"]
                    .as_str()
                    .or_else(|| event["phase"].as_str())
                    .unwrap_or_default(),
                48,
            ),
        };
        let limit = match kind {
            "user" => 384,
            "assistant" => 100,
            "message" | "cli-message" | "route-assignment" => 72,
            "watch-response" | "watch-prompt" => 48,
            "status" => 35,
            "tool-call" => 28,
            _ => 0,
        };
        let text = event["title"]
            .as_str()
            .or_else(|| event["text"].as_str())
            .or_else(|| event["parts"][0]["text"].as_str())
            .unwrap_or_default();
        self.events.push(Row {
            i,
            node: event["node"].as_u64(),
            kind: kind.to_owned(),
            tag,
            preview: hint(text, limit),
        });
    }

    pub(super) fn encode(&self) -> Option<Vec<u8>> {
        serde_toon::to_vec(self).ok()
    }
}

/// Bound work as well as output, even on long runs of whitespace.
fn hint(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let prefix = &text[..text.floor_char_boundary(limit)];
    let mut hint = prefix
        .split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if prefix.len() < text.len() {
        hint.push('…');
    }
    hint
}
