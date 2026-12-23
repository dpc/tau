//! Tool registry: dispatches a `ToolStarted` to the right handler.

use std::sync::mpsc;

use tau_proto::{
    CborValue, Event, ToolError, ToolResult, ToolResultKind, ToolUseState, ToolUseStatus,
    cbor_array_field,
};

use crate::display::{ToolFailure, ToolOutput};

pub(crate) mod apply_patch;
pub(crate) mod edit;
mod exec_text;
pub(crate) mod find;
pub(crate) mod grep;
pub(crate) mod ls;
pub(crate) mod read;
pub(crate) mod replace;
pub(crate) mod shell;
pub(crate) mod workdir;
pub(crate) mod world;

#[cfg(any(test, feature = "echo-agent"))]
pub const ECHO_TOOL_NAME: &str = "echo";
pub const READ_TOOL_NAME: &str = "read";
pub const EXPORT_TOOL_NAME: &str = "export";
pub const IMPORT_TOOL_NAME: &str = "import";
pub const EDIT_TOOL_NAME: &str = "edit";
pub const REPLACE_TOOL_NAME: &str = "replace";
pub const APPLY_PATCH_TOOL_NAME: &str = "apply_patch";
pub const SHELL_TOOL_NAME: &str = "shell";
pub const WORKDIR_TOOL_NAME: &str = "workdir";
pub const GPT_SHELL_TOOL_NAME: &str = "gpt_shell";
pub const GREP_TOOL_NAME: &str = "grep";
pub const FIND_TOOL_NAME: &str = "find";
pub const LS_TOOL_NAME: &str = "ls";

/// Provider-facing argument dialect for a shell execution surface.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ShellSurface {
    /// Tau's generic `shell` surface.
    Generic,
    /// ChatGPT/Codex-facing `exec_command` surface.
    ChatGpt,
}

impl ShellSurface {
    /// Resolve a known internal shell tool name to its surface.
    pub(crate) fn for_tool_name(tool_name: &str) -> Option<Self> {
        match tool_name {
            SHELL_TOOL_NAME => Some(Self::Generic),
            GPT_SHELL_TOOL_NAME => Some(Self::ChatGpt),
            _ => None,
        }
    }

    /// Return this surface's required command argument.
    pub(crate) const fn command_argument(self) -> &'static str {
        match self {
            Self::Generic => "command",
            Self::ChatGpt => "cmd",
        }
    }

    /// Return this surface's call-local directory argument.
    pub(crate) const fn directory_argument(self) -> &'static str {
        match self {
            Self::Generic => "cwd",
            Self::ChatGpt => "workdir",
        }
    }
}

/// Select the producer budget independently of request limits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextMode {
    Direct,
    Exec,
}

impl TextMode {
    fn for_call(invoke: &tau_proto::ToolStarted) -> Self {
        if invoke.parent_call_id.is_some() {
            Self::Exec
        } else {
            Self::Direct
        }
    }
}

/// Execute a tool and return the response event(s).
pub(crate) fn execute_tool(invoke: tau_proto::ToolStarted, world: world::ShellWorld) -> Vec<Event> {
    #[cfg(any(test, feature = "echo-agent"))]
    if invoke.tool_name == ECHO_TOOL_NAME {
        let mut events = Vec::new();
        if let Err(failure) = world.finish() {
            push_failure(&mut events, invoke, failure);
            return events;
        }
        return vec![Event::ToolResult(ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: invoke.call_id,
            tool_name: invoke.tool_name,
            tool_type: tau_proto::ToolType::Function,
            result: invoke.arguments,
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display: None,
            originator: invoke.originator.clone(),
        })];
    }

    if invoke.tool_name == WORKDIR_TOOL_NAME {
        unreachable!("workdir is dispatched through the metadata transaction path");
    }

    let mode = TextMode::for_call(&invoke);
    if invoke.tool_name == READ_TOOL_NAME {
        return wrap_pure(invoke, world, |args, world| {
            read::read_file(mode, args, world)
        });
    }
    if invoke.tool_name == EDIT_TOOL_NAME {
        return wrap_pure(invoke, world, |args, world| {
            edit::edit_file(mode, args, world)
        });
    }
    if invoke.tool_name == REPLACE_TOOL_NAME {
        return wrap_pure(invoke, world, replace::replace_file);
    }
    if invoke.tool_name == APPLY_PATCH_TOOL_NAME {
        return wrap_pure(invoke, world, apply_patch::apply_patch);
    }
    if invoke.tool_name == GREP_TOOL_NAME {
        return wrap_pure(invoke, world, |arguments, _world| {
            grep::run_grep(mode, arguments)
        });
    }
    if invoke.tool_name == FIND_TOOL_NAME {
        return wrap_pure(invoke, world, |arguments, _world| {
            find::run_find(mode, arguments)
        });
    }
    if invoke.tool_name == LS_TOOL_NAME {
        return wrap_pure(invoke, world, |args, world| ls::run_ls(mode, args, world));
    }

    if invoke.tool_name == SHELL_TOOL_NAME || invoke.tool_name == GPT_SHELL_TOOL_NAME {
        unreachable!("shell tools are dispatched through dispatch_cancellable_shell_tool");
    }

    let mut events = Vec::new();
    let finish = world.finish();
    push_failure(
        &mut events,
        invoke,
        finish
            .err()
            .unwrap_or_else(|| ToolFailure::new("unknown tool".to_owned())),
    );
    events
}

pub(crate) fn execute_cancellable_tool(
    invoke: tau_proto::ToolStarted,
    world: world::ShellWorld,
    cancel_rx: mpsc::Receiver<()>,
) -> CancellableToolOutcome {
    let mode = TextMode::for_call(&invoke);
    let result = if invoke.tool_name == GREP_TOOL_NAME {
        grep::run_grep_cancellable(mode, &invoke.arguments, Some(cancel_rx))
    } else if invoke.tool_name == FIND_TOOL_NAME {
        find::run_find_cancellable(mode, &invoke.arguments, Some(&cancel_rx))
    } else {
        return CancellableToolOutcome::Finished(execute_tool(invoke, world));
    };
    let finish = world.finish();
    match (result, finish) {
        (Ok(CancellableToolRun::Finished(output)), Ok(())) => {
            let mut events = Vec::new();
            push_output(&mut events, invoke, *output);
            CancellableToolOutcome::Finished(events)
        }
        (Ok(CancellableToolRun::Cancelled), _) => CancellableToolOutcome::Cancelled,
        (Ok(CancellableToolRun::Finished(_)), Err(failure))
        | (Err(failure), Ok(()))
        | (Err(failure), Err(_)) => {
            let mut events = Vec::new();
            push_failure(&mut events, invoke, failure);
            CancellableToolOutcome::Finished(events)
        }
    }
}

pub(crate) enum CancellableToolOutcome {
    Finished(Vec<Event>),
    Cancelled,
}

pub(crate) enum CancellableToolRun {
    Finished(Box<ToolOutput>),
    Cancelled,
}
/// Common Ok/Err → Result/Error wrapping for tool handlers. The handler's
/// display descriptor and purpose-built failure details are forwarded to the
/// event, then the world is finished so VCR recordings are saved and replays
/// assert all operations were consumed.
fn wrap_pure(
    invoke: tau_proto::ToolStarted,
    mut world: world::ShellWorld,
    handler: impl FnOnce(&CborValue, &mut world::ShellWorld) -> Result<ToolOutput, ToolFailure>,
) -> Vec<Event> {
    let mut events = Vec::new();
    let result = handler(&invoke.arguments, &mut world);
    let finish = world.finish();
    match (result, finish) {
        (Ok(output), Ok(())) => push_output(&mut events, invoke, output),
        (Ok(_), Err(failure)) | (Err(failure), Ok(())) | (Err(failure), Err(_)) => {
            push_failure(&mut events, invoke, failure);
        }
    }
    events
}

fn push_output(events: &mut Vec<Event>, invoke: tau_proto::ToolStarted, output: ToolOutput) {
    let ToolOutput {
        result,
        provider_content,
        display,
    } = output;
    events.push(Event::ToolResult(ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id,
        tool_name: invoke.tool_name,
        tool_type: tau_proto::ToolType::Function,
        result,
        provider_content,
        kind: ToolResultKind::Final,
        display: Some(display),
        originator: invoke.originator.clone(),
    }));
}

fn push_failure(events: &mut Vec<Event>, invoke: tau_proto::ToolStarted, failure: ToolFailure) {
    let ToolFailure {
        message,
        details,
        display,
    } = failure;
    events.push(Event::ToolError(ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: invoke.call_id,
        tool_name: invoke.tool_name,
        tool_type: tau_proto::ToolType::Function,
        message,
        details: details.map(|details| *details),
        display: Some(*display),
        originator: invoke.originator.clone(),
    }));
}

/// Compact invocation identity shared by queued and active lifecycle reports.
/// Follow [`ToolUseState`]'s status line guidelines: retain neither argument
/// trees nor potentially large edit/command bodies with a queued call.
pub(crate) fn request_label(name: &str, arguments: &CborValue) -> String {
    let text = |key| shell::borrowed_text_field(arguments, key);
    let field = |key| compact_label(text(key).unwrap_or_default());
    let path = || field("path");
    let search_path = || compact_label(text("path").unwrap_or("."));
    if let Some(surface) = ShellSurface::for_tool_name(name) {
        return shell::command_label(text(surface.command_argument()).unwrap_or_default());
    }
    match name {
        READ_TOOL_NAME => {
            let ranges = cbor_array_field(arguments, "ranges")
                .map(format_requested_read_line_ranges)
                .unwrap_or_else(|| format_requested_read_line_range(arguments));
            format!("{} {ranges}", path())
        }
        EXPORT_TOOL_NAME | REPLACE_TOOL_NAME => path(),
        WORKDIR_TOOL_NAME => text("path")
            .map(compact_label)
            .unwrap_or_else(|| "get".into()),
        IMPORT_TOOL_NAME => text("key")
            .and_then(|text| tau_proto::parse_blob_reference(text).ok())
            .map_or_else(|| field("key"), |key| tau_proto::blob_uri(&key)),
        EDIT_TOOL_NAME => match cbor_array_field(arguments, "edits") {
            Some(edits) => format!("{} {}", path(), format_requested_edit_line_ranges(edits)),
            None => path(),
        },
        APPLY_PATCH_TOOL_NAME => match arguments {
            CborValue::Text(patch) => format!("{} B", patch.len()),
            _ => String::new(),
        },
        FIND_TOOL_NAME => format!("{} in {}", field("pattern"), search_path()),
        GREP_TOOL_NAME => {
            let pattern = field("pattern");
            let mut args = format!("\"{pattern}\" in {}", search_path());
            if let Some(glob) = text("glob") {
                args.push_str(&format!(" [{}]", compact_label(glob)));
            }
            args
        }
        LS_TOOL_NAME => search_path(),
        crate::dir_lock::DIR_LOCK_TOOL_NAME => {
            format!("{} {}", field("command"), field("directory"))
        }
        // Socket references are bearers. Only show endpoint classes and
        // prefixes of well-formed local handles, even on validation errors.
        "socket_expose" => match text("target") {
            Some(target) if target.starts_with('/') => "Unix".into(),
            Some(_) => "TCP".into(),
            None => String::new(),
        },
        "socket_forward" => "local Unix".into(),
        "socket_close" => socket_handle_label(text("handle")),
        _ => String::new(),
    }
}

/// Summarize a local socket control without echoing an arbitrary argument.
pub(crate) fn socket_handle_label(handle: Option<&str>) -> String {
    match handle {
        Some(h) if h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
            format!("{}…", &h[..8])
        }
        _ => "local handle".into(),
    }
}

/// Bound and escape untrusted text before retaining it with a call.
pub(crate) fn compact_label(text: &str) -> String {
    let mut label = String::new();
    for c in text.chars() {
        if label.len() >= 192 {
            label.push('…');
            break;
        }
        if c.is_control() {
            label.extend(c.escape_default());
        } else {
            label.push(c);
        }
    }
    label
}

/// Describe a pending request without implying that effects have occurred.
pub(crate) fn initial_display(invoke: &tau_proto::ToolStarted) -> Option<ToolUseState> {
    let args = request_label(invoke.tool_name.as_str(), &invoke.arguments);
    (!args.is_empty()).then(|| ToolUseState {
        args,
        status: ToolUseStatus::InProgress,
        status_text: tau_proto::PROGRESS_INDICATOR_TEXT.to_owned(),
        ..Default::default()
    })
}

fn format_requested_read_line_ranges(values: &[CborValue]) -> String {
    format_requested_ranges(values, format_requested_read_line_range)
}

fn format_requested_edit_line_ranges(values: &[CborValue]) -> String {
    format_requested_ranges(values, format_requested_edit_line_range)
}

fn format_requested_ranges(values: &[CborValue], format_range: fn(&CborValue) -> String) -> String {
    let ranges: Vec<String> = values
        .iter()
        .take(8)
        .map(format_range)
        .filter(|range| !range.is_empty())
        .collect();
    if ranges.is_empty() {
        "..".to_owned()
    } else {
        let mut label = ranges.join(",");
        if values.len() > 8 {
            label.push_str(",…");
        }
        label
    }
}

fn format_requested_edit_line_range(arguments: &CborValue) -> String {
    let start_line = positive_usize_field(arguments, "start_line");
    let end_line_exclusive = positive_usize_field(arguments, "end_line_exclusive");
    match (start_line, end_line_exclusive) {
        (None, None) => "..".to_owned(),
        (Some(start), Some(end)) => format!("{start}..<{end}"),
        (Some(start), None) => format!("{start}..<"),
        (None, Some(end)) => format!("?..<{end}"),
    }
}

fn format_requested_read_line_range(arguments: &CborValue) -> String {
    let start_line = positive_usize_field(arguments, "start_line");
    let end_line = positive_usize_field(arguments, "end_line");
    match (start_line, end_line) {
        (None, None) => "..".to_owned(),
        (Some(start), None) => format!("{start}.."),
        (None, Some(end)) => format!("1..{end}"),
        (Some(start), Some(end)) => format!("{start}..{end}"),
    }
}

fn positive_usize_field(arguments: &CborValue, key: &str) -> Option<usize> {
    let value = tau_proto::cbor_int_field(arguments, key)?;
    if value < 1 {
        return None;
    }
    usize::try_from(value).ok()
}
