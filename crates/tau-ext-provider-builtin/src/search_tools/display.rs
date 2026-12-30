//! Standalone search status rows for direct and code-mode calls.

use std::fmt::Write as _;

use tau_proto::{ToolUseState, ToolUseStatus};
use tau_provider_codex::search::Command;

/// Compact identity retained for complete replacement rows. See the
/// [tool status line guidelines](ToolUseState#tool-status-line-guidelines).
pub(super) struct SearchDisplay {
    /// The validated search operation.
    mode: &'static str,
    /// Bounded, display-safe command details.
    args: String,
}

impl SearchDisplay {
    /// Project just the validated command, excluding request settings.
    pub(super) fn new(command: &Command) -> Self {
        let (mode, args) = match command {
            Command::Query(query) => ("query", preview(query)),
            Command::Open { page, line } => {
                let mut target = page_label(page);
                if let Some(line) = line {
                    let _ = write!(target, " line {line}");
                }
                ("open", target)
            }
            Command::Find { page, pattern } => (
                "find",
                format!("{} in {}", preview(pattern), page_label(page)),
            ),
            Command::Click { page, link } => ("click", format!("{} link {link}", page_label(page))),
        };
        Self { mode, args }
    }

    /// Build a standalone row, independent of earlier progress events.
    pub(super) fn state(&self, status: ToolUseStatus, status_text: &str) -> ToolUseState {
        ToolUseState {
            mode: self.mode.into(),
            args: self.args.clone(),
            status,
            status_text: status_text.into(),
            ..Default::default()
        }
    }
}

fn page_label(page: &str) -> String {
    // URLs may carry credentials in userinfo, paths, and queries. Show only
    // the host. Keep ordinary opaque references, not malformed URL contents.
    if let Ok(url) = url::Url::parse(page) {
        return url.host_str().map_or_else(|| "(page)".into(), preview);
    }
    if page
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return preview(page);
    }
    "(page)".into()
}

fn preview(text: &str) -> String {
    const MAX_BYTES: usize = 64;
    const ELLIPSIS: &str = "…";
    let mut label = String::new();
    let mut ellipsis_boundary = 0;
    for ch in text.chars() {
        if tau_proto::requires_visible_escape(ch) {
            let _ = write!(label, "\\u{{{:04X}}}", ch as u32);
        } else {
            label.push(ch);
        }
        if label.len() > MAX_BYTES {
            label.truncate(ellipsis_boundary);
            label.push_str(ELLIPSIS);
            break;
        }
        if label.len() <= MAX_BYTES - ELLIPSIS.len() {
            ellipsis_boundary = label.len();
        }
    }
    label
}
