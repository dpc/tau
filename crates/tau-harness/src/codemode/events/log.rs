//! Per-feed deltas. Keep live identities until terminal even after reporting
//! their launch; never retain full producer values here.
use std::collections::BTreeMap;
use std::ops::Bound;

use serde_json::Value;

const MAX_ROWS: usize = 1024;
const MAX_BYTES: usize = 2048;

#[derive(Default)]
pub(super) struct Log {
    /// At most the live handle limit, including reserved cancellation.
    live: BTreeMap<u64, (String, Option<String>)>,
    /// Highest allocated handle at the last drain.
    through: u64,
    /// Evict ordinary successes before exceptions and unusual receipts.
    completed: BTreeMap<(bool, u64), String>,
    /// Completed calls discarded before rendering.
    omitted: usize,
}

impl Log {
    pub(super) fn launch(&mut self, id: u64, name: &str, command: Option<&str>) {
        self.live
            .insert(id, (name.to_owned(), command.map(short_command)));
    }

    pub(super) fn complete(
        &mut self,
        id: u64,
        event: Option<&Value>,
    ) -> Option<(String, Option<String>)> {
        let (name, command) = self.live.remove(&id)?;
        let note = exception(event, &name, command.is_some());
        let label = format!("{} {}", compact(&name, 80), note.as_deref().unwrap_or("ok"));
        self.completed.insert((note.is_some(), id), label);
        if self.completed.len() > MAX_ROWS {
            self.completed.pop_first();
            self.omitted += 1;
        }
        Some((name, command))
    }

    pub(super) fn drain(&mut self, last: u64) -> String {
        let mut rows = std::mem::take(&mut self.completed);
        for (&id, (name, _)) in self
            .live
            .range((Bound::Excluded(self.through), Bound::Unbounded))
        {
            rows.insert((false, id), format!("{} pending", compact(name, 80)));
        }
        self.through = last;
        if rows.is_empty() {
            return String::new();
        }

        // Pack newest important runs first, then display in dispatch order.
        // Reserve space for framing and the omission count.
        let mut remaining = MAX_BYTES - 64;
        let mut omitted = std::mem::take(&mut self.omitted);
        let mut lines = BTreeMap::new();
        let mut rows = rows.into_iter().rev().peekable();
        while let Some(((important, end), label)) = rows.next() {
            let mut start = end;
            while rows
                .next_if(|((priority, id), text)| {
                    *priority == important && *id == start - 1 && text == &label
                })
                .is_some()
            {
                start -= 1;
            }
            let line = if start == end {
                format!("\n{start} {label}")
            } else {
                format!("\n{start}..{end} {label}")
            };
            if line.len() <= remaining {
                remaining -= line.len();
                lines.insert(start, line);
            } else {
                omitted += (end - start + 1) as usize;
            }
        }
        let mut out = String::from("call-trace:");
        for line in lines.values() {
            out.push_str(line);
        }
        if omitted != 0 {
            out.push_str(&format!("\n{omitted} omitted"));
        }
        out
    }
}

/// Retain both ends of the invocation without admitting extra header lines.
fn short_command(command: &str) -> String {
    let normalized = command.chars().map(|c| {
        if c.is_whitespace() || c.is_control() {
            ' '
        } else {
            c
        }
    });
    if normalized.clone().take(33).count() <= 32 {
        return normalized.collect();
    }
    let mut text: String = normalized.clone().take(16).collect();
    text.push('…');
    let tail: Vec<_> = normalized.rev().take(15).collect();
    text.extend(tail.into_iter().rev());
    text
}

fn compact(text: &str, bytes: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if out.len() + c.len_utf8() > bytes {
            out.push('…');
            break;
        }
        out.push(if c.is_control() || c.is_whitespace() {
            ' '
        } else {
            c
        });
    }
    out
}

/// Ordinary successes have no note. Preserve everything else preferentially.
fn exception(event: Option<&Value>, name: &str, shell: bool) -> Option<String> {
    let Some(event) = event else {
        return Some("err: terminal result exceeds retention limit".into());
    };
    if let Some(error) = event["error"].as_str() {
        let mut summary = format!("err: {}", compact(error, 160));
        if let Some(detail) = event["details"]
            .as_str()
            .filter(|s| !s.is_empty() && *s != error)
        {
            summary.push_str(": ");
            summary.push_str(&compact(detail, 240));
        }
        if summary.ends_with('…') && name == "message" {
            summary.push_str(" check recall before retry");
        }
        return Some(summary);
    }
    if event["cancelled"] == true {
        return Some("cancelled".into());
    }
    let result = &event["result"];
    if shell {
        return shell_status(result);
    }
    if name == "message" {
        let reviewed = result["status"] == "accepted_for_review";
        let warning = result.get("warning").is_some();
        if !reviewed && !warning {
            return None;
        }
        let mut receipt = if reviewed {
            let mut s = String::from("accepted_for_review");
            if result["remote_delivery"] == "not_sent" {
                s.push_str(" not_sent");
            }
            if result["intended_recipient_status"] == "pending_review" {
                s.push_str(" pending_review");
            }
            s
        } else {
            String::from("ok")
        };
        if warning {
            receipt.push_str(" warning: check recall before retry");
        }
        return Some(receipt);
    }
    None
}

fn shell_status(result: &Value) -> Option<String> {
    let facts = &result["shell_process_facts"];
    let success = facts["reason"] == "exit" && facts["exit_code"] == 0;
    let truncated = result["truncated"] == true;
    let lossy = result["valid_utf8"] == false;
    let stderr = result["stderr"].as_str().is_some_and(|s| !s.is_empty());
    if success && !truncated && !lossy && !stderr {
        return None;
    }
    let mut status = if success {
        String::from("ok")
    } else {
        compact(facts["reason"].as_str().unwrap_or("status unavailable"), 32)
    };
    if !success {
        if let Some(code) = facts["exit_code"].as_i64() {
            status.push_str(&format!(" {code}"));
        }
        if let Some(signal) = facts["signal"].as_i64() {
            if facts["reason"] != "signal" {
                status.push_str(" signal");
            }
            status.push_str(&format!(" {signal}"));
        }
    }
    if truncated {
        status.push_str(" truncated");
    }
    if lossy {
        status.push_str(" lossy");
    }
    if stderr {
        status.push_str(" stderr");
    }
    Some(status)
}
