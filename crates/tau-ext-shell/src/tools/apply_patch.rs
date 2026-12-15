//! `apply_patch` custom tool: parse Codex-style patch text and apply it.

use std::collections::HashSet;
use std::io as path_std_io;
use std::path::{Path, PathBuf};

use tau_proto::{CborValue, ToolUsePayload};

use crate::diff::compute_diff;
use crate::display::{ToolFailure, ToolOutput};
use crate::tools::find::escape_path_text;
use crate::tools::world::{MAX_SAFE_FILE_READ_BYTES, ShellWorld};

const MAX_CONTEXT_MISMATCH_DETAIL_BYTES: usize = 4 * 1024;
const MAX_CONTEXT_MISMATCH_PATH_BYTES: usize = 1024;

/// The single-environment grammar from openai/codex's
/// codex-rs/core/assets/tools/apply_patch.lark.
pub(crate) const APPLY_PATCH_LARK_GRAMMAR: &str = include_str!("apply_patch.lark");

pub(crate) fn apply_patch(
    arguments: &CborValue,
    world: &mut ShellWorld,
) -> Result<ToolOutput, ToolFailure> {
    let patch = patch_text(arguments)?;

    let hunks = parse_patch(patch).map_err(ToolFailure::new)?;
    let changes = match apply_hunks(&hunks, world) {
        Ok(changes) => changes,
        Err(failure) => {
            let details = failure_details(&failure);
            let mut tool_failure = if matches!(failure.kind, FailureKind::TargetExists { .. }) {
                ToolFailure::identifier(failure.message)
            } else {
                ToolFailure::new(failure.message)
            }
            .with_payload(display_payload_for_failure(&failure.changes));
            populate_change_display(&mut tool_failure.display, &failure.changes);
            if let Some(details) = details {
                tool_failure = tool_failure.with_details(details);
            }
            return Err(tool_failure);
        }
    };

    let summary = format_summary(&changes);
    let payload = display_payload_for_changes(&changes, &summary);
    let result = tau_proto::ToolOutput::new()
        .format("status path...")
        .body(summary.clone())
        .into_cbor()
        .expect("valid patch summary");

    let mut display = crate::display::ok_display("");
    populate_change_display(&mut display, &changes);
    display.payload = payload;
    Ok(ToolOutput {
        result,
        provider_content: Vec::new(),
        display,
    })
}

pub(crate) fn lock_directories_in_dir(
    arguments: &CborValue,
    cwd: &Path,
) -> Result<Vec<PathBuf>, ToolFailure> {
    let patch = patch_text(arguments)?;
    let hunks = parse_patch(patch).map_err(ToolFailure::new)?;
    let mut dirs = Vec::new();

    for hunk in &hunks {
        match hunk {
            Hunk::Add { path, .. } => {
                let abs = resolve_path(cwd, path);
                dirs.push(crate::dir_lock::canonical_write_lock_dir(&abs)?);
            }
            Hunk::Delete { path } => {
                let abs = resolve_path(cwd, path);
                dirs.push(crate::dir_lock::canonical_path_parent(&abs)?);
            }
            Hunk::Update {
                path, move_path, ..
            } => {
                let abs = resolve_path(cwd, path);
                if let Some(move_path) = move_path {
                    dirs.push(crate::dir_lock::canonical_path_parent(&abs)?);
                    let dest_abs = resolve_path(cwd, move_path);
                    dirs.push(crate::dir_lock::canonical_write_lock_dir(&dest_abs)?);
                } else {
                    dirs.push(crate::dir_lock::canonical_update_lock_dir(&abs)?);
                }
            }
        }
    }

    Ok(dirs)
}

fn patch_text(arguments: &CborValue) -> Result<&str, ToolFailure> {
    match arguments {
        CborValue::Text(text) => Ok(text),
        _ => Err(ToolFailure::new(
            "apply_patch expects freeform patch text, not a structured payload",
        )),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Hunk {
    Add {
        path: PathBuf,
        contents: String,
    },
    Delete {
        path: PathBuf,
    },
    Update {
        path: PathBuf,
        move_path: Option<PathBuf>,
        chunks: Vec<UpdateChunk>,
    },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct UpdateChunk {
    change_context: Option<String>,
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    /// Paired offsets of unchanged lines in the old and new sequences.
    context: Vec<(usize, usize)>,
    is_end_of_file: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChangeStatus {
    Add,
    Modify,
    Delete,
}

impl ChangeStatus {
    fn short_name(self) -> &'static str {
        match self {
            Self::Add => "A",
            Self::Modify => "M",
            Self::Delete => "D",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AppliedChange {
    display_path: String,
    path: PathBuf,
    status: ChangeStatus,
    old_content: String,
    new_content: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
/// One failed patch application plus truthful evidence of any earlier effects.
struct ApplyPatchFailure {
    /// Single-line provider-visible failure summary.
    message: String,
    /// Evidence specific to the failing operation.
    kind: FailureKind,
    /// Files changed before the failure occurred.
    changes: Vec<AppliedChange>,
}

#[derive(Debug, Eq, PartialEq)]
enum FailureKind {
    Plain,
    TargetExists { path: String },
    ContextMismatch { path: String, recovery: String },
}

impl ApplyPatchFailure {
    fn new(message: impl Into<String>, changes: &[AppliedChange]) -> Self {
        Self {
            message: message.into(),
            kind: FailureKind::Plain,
            changes: changes.to_vec(),
        }
    }

    fn with_recovery_output(mut self, path: &Path, recovery_output: String) -> Self {
        self.kind = FailureKind::ContextMismatch {
            path: render_path(path),
            recovery: recovery_output,
        };
        self
    }
}

fn apply_hunks(
    hunks: &[Hunk],
    world: &mut ShellWorld,
) -> Result<Vec<AppliedChange>, ApplyPatchFailure> {
    if hunks.is_empty() {
        return Err(ApplyPatchFailure::new("No files were modified.", &[]));
    }

    HunkApplier::new(world, hunks.len()).apply(hunks)
}

struct HunkApplier<'world> {
    /// Filesystem abstraction used for reads, writes, and deletes.
    world: &'world mut ShellWorld,
    /// Directory used to resolve relative patch paths.
    cwd: PathBuf,
    /// Changes already applied, used both for summaries and partial failures.
    changes: Vec<AppliedChange>,
}

impl<'world> HunkApplier<'world> {
    fn new(world: &'world mut ShellWorld, expected_hunks: usize) -> Self {
        Self {
            cwd: world.current_dir().to_path_buf(),
            world,
            changes: Vec::with_capacity(expected_hunks),
        }
    }

    fn apply(mut self, hunks: &[Hunk]) -> Result<Vec<AppliedChange>, ApplyPatchFailure> {
        for hunk in hunks {
            self.apply_hunk(hunk)?;
        }
        Ok(self.changes)
    }

    fn apply_hunk(&mut self, hunk: &Hunk) -> Result<(), ApplyPatchFailure> {
        match hunk {
            Hunk::Add { path, contents } => {
                self.apply_add(path, contents)?;
            }
            Hunk::Delete { path } => {
                self.apply_delete(path)?;
            }
            Hunk::Update {
                path,
                move_path,
                chunks,
            } => {
                self.apply_update(path, move_path.as_deref(), chunks)?;
            }
        }
        Ok(())
    }

    fn apply_add(&mut self, path: &Path, contents: &str) -> Result<(), ApplyPatchFailure> {
        let abs = resolve_path(&self.cwd, path);
        if self.read_optional_file(&abs)?.is_some() {
            let mut failure = self.failure("patch-target-exists".to_owned());
            failure.kind = FailureKind::TargetExists {
                path: render_path(&abs),
            };
            return Err(failure);
        }
        write_file_creating_parent(&abs, contents, self.world).map_err(|error| {
            self.failure(format!(
                "Failed to write file {}: {}",
                render_path(&abs),
                render_diagnostic(error)
            ))
        })?;
        self.changes.push(AppliedChange {
            display_path: render_path(path),
            path: abs,
            status: ChangeStatus::Add,
            old_content: String::new(),
            new_content: Some(contents.to_owned()),
        });
        Ok(())
    }

    fn apply_delete(&mut self, path: &Path) -> Result<(), ApplyPatchFailure> {
        let abs = resolve_path(&self.cwd, path);
        self.ensure_not_dir_for_delete(&abs)?;
        let old_content = self.read_file_to_delete(&abs)?;
        self.remove_file_to_delete(&abs)?;
        self.changes.push(AppliedChange {
            display_path: render_path(path),
            path: abs,
            status: ChangeStatus::Delete,
            old_content,
            new_content: None,
        });
        Ok(())
    }

    fn apply_update(
        &mut self,
        path: &Path,
        move_path: Option<&Path>,
        chunks: &[UpdateChunk],
    ) -> Result<(), ApplyPatchFailure> {
        let abs = resolve_path(&self.cwd, path);
        let old_content = self.read_file_to_update(&abs)?;
        let new_content =
            derive_new_contents_from_chunks(&abs, &old_content, chunks).map_err(|diagnostic| {
                let failure = self.failure(diagnostic.message);
                match diagnostic.recovery_output {
                    Some(output) => failure.with_recovery_output(&abs, output),
                    None => failure,
                }
            })?;

        if let Some(move_path) = move_path {
            self.apply_move_update(&abs, move_path, old_content, new_content)
        } else {
            self.apply_in_place_update(path, abs, old_content, new_content)
        }
    }

    fn apply_in_place_update(
        &mut self,
        path: &Path,
        abs: PathBuf,
        old_content: String,
        new_content: String,
    ) -> Result<(), ApplyPatchFailure> {
        self.world
            .write_file(&abs, new_content.as_bytes())
            .map_err(|error| {
                self.failure(format!(
                    "Failed to write file {}: {}",
                    render_path(&abs),
                    render_diagnostic(error)
                ))
            })?;
        self.changes.push(AppliedChange {
            display_path: render_path(path),
            path: abs,
            status: ChangeStatus::Modify,
            old_content,
            new_content: Some(new_content),
        });
        Ok(())
    }

    fn apply_move_update(
        &mut self,
        source_abs: &Path,
        move_path: &Path,
        old_content: String,
        new_content: String,
    ) -> Result<(), ApplyPatchFailure> {
        let dest_abs = resolve_path(&self.cwd, move_path);
        if self.read_optional_file(&dest_abs)?.is_some() {
            return Err(self.failure(format!(
                "Move destination already exists: {}",
                render_path(&dest_abs)
            )));
        }
        let dest_write_change_index =
            self.write_and_record_move_destination(move_path, &dest_abs, &new_content)?;
        self.remove_move_source(source_abs)?;
        // Until the source removal succeeds, failures must report the already
        // written destination as a partial Add. Only the fully successful move
        // is summarized as one Modify of the original file.
        self.changes[dest_write_change_index] = AppliedChange {
            display_path: render_path(move_path),
            path: source_abs.to_path_buf(),
            status: ChangeStatus::Modify,
            old_content,
            new_content: Some(new_content),
        };
        Ok(())
    }

    fn write_and_record_move_destination(
        &mut self,
        move_path: &Path,
        dest_abs: &Path,
        new_content: &str,
    ) -> Result<usize, ApplyPatchFailure> {
        write_file_creating_parent(dest_abs, new_content, self.world).map_err(|error| {
            self.failure(format!(
                "Failed to write file {}: {}",
                render_path(dest_abs),
                render_diagnostic(error)
            ))
        })?;
        let change_index = self.changes.len();
        self.changes.push(AppliedChange {
            display_path: render_path(move_path),
            path: dest_abs.to_path_buf(),
            status: ChangeStatus::Add,
            old_content: String::new(),
            new_content: Some(new_content.to_owned()),
        });
        Ok(change_index)
    }

    fn ensure_not_dir_for_delete(&mut self, abs: &Path) -> Result<(), ApplyPatchFailure> {
        if self
            .world
            .is_dir(abs)
            .map_err(|_| self.failure(format!("Failed to delete file {}", render_path(abs))))?
        {
            return Err(self.failure(format!("Failed to delete file {}", render_path(abs))));
        }
        Ok(())
    }

    fn read_file_to_delete(&mut self, abs: &Path) -> Result<String, ApplyPatchFailure> {
        self.world
            .read_to_string_limited(abs, MAX_SAFE_FILE_READ_BYTES)
            .map_err(|_| self.failure(format!("Failed to delete file {}", render_path(abs))))
    }

    fn remove_file_to_delete(&mut self, abs: &Path) -> Result<(), ApplyPatchFailure> {
        self.world
            .remove_file(abs)
            .map_err(|_| self.failure(format!("Failed to delete file {}", render_path(abs))))
    }

    fn read_file_to_update(&mut self, abs: &Path) -> Result<String, ApplyPatchFailure> {
        self.world
            .read_to_string_limited(abs, MAX_SAFE_FILE_READ_BYTES)
            .map_err(|error| {
                self.failure(format!(
                    "Failed to read file to update {}: {}",
                    render_path(abs),
                    render_diagnostic(error)
                ))
            })
    }

    fn remove_move_source(&mut self, source_abs: &Path) -> Result<(), ApplyPatchFailure> {
        let message = || format!("Failed to remove original {}", render_path(source_abs));
        if self
            .world
            .is_dir(source_abs)
            .map_err(|_| self.failure(message()))?
        {
            return Err(self.failure(message()));
        }
        self.world
            .remove_file(source_abs)
            .map_err(|_| self.failure(message()))
    }

    fn read_optional_file(&mut self, path: &Path) -> Result<Option<String>, ApplyPatchFailure> {
        read_optional_file(path, self.world).map_err(|message| self.failure(message))
    }

    fn failure(&self, message: impl Into<String>) -> ApplyPatchFailure {
        ApplyPatchFailure::new(message, &self.changes)
    }
}

fn display_payload_for_changes(changes: &[AppliedChange], summary: &str) -> Option<ToolUsePayload> {
    let files = changes
        .iter()
        .map(|change| {
            let new_content = change.new_content.as_deref().unwrap_or_default();
            tau_proto::FileDiffSummary {
                path: change.display_path.clone(),
                diff: compute_diff(&change.old_content, new_content),
            }
        })
        .collect::<Vec<_>>();
    if files.is_empty() {
        Some(ToolUsePayload::Text {
            text: summary.to_owned(),
        })
    } else {
        Some(ToolUsePayload::Diffs { files })
    }
}

fn display_payload_for_failure(changes: &[AppliedChange]) -> Option<ToolUsePayload> {
    if changes.is_empty() {
        return None;
    }

    let summary = format_partial_summary(changes);
    display_payload_for_changes(changes, &summary)
}

fn populate_change_display(display: &mut tau_proto::ToolUseState, changes: &[AppliedChange]) {
    let Some(first) = changes.first() else {
        return;
    };
    let mut distinct_paths = HashSet::new();
    for change in changes {
        distinct_paths.insert(change.display_path.as_str());
    }
    display.args = first.display_path.clone();
    if distinct_paths.len() > 1 {
        display.args.push_str(",…");
    }
    display
        .info_chips
        .push(format!("{}F", distinct_paths.len()));
}

fn failure_details(failure: &ApplyPatchFailure) -> Option<CborValue> {
    let mut details = tau_proto::ToolOutput::new();
    let mut data = Vec::new();
    match &failure.kind {
        FailureKind::Plain if failure.changes.is_empty() => return None,
        FailureKind::Plain => {}
        FailureKind::TargetExists { path } => {
            details = details.custom_header("path", path);
            data.push(("path".into(), path.clone().into()));
        }
        FailureKind::ContextMismatch { path, recovery } => {
            details = details.body(recovery);
            data.push(("path".into(), path.clone().into()));
        }
    }
    let changes: Vec<_> = failure
        .changes
        .iter()
        .map(|change| {
            CborValue::Map(vec![
                (
                    CborValue::Text("status".to_owned()),
                    CborValue::Text(change.status.short_name().to_owned()),
                ),
                (
                    CborValue::Text("path".to_owned()),
                    CborValue::Text(change.display_path.clone()),
                ),
            ])
        })
        .collect();
    if !failure.changes.is_empty() {
        let summary = format_partial_summary(&failure.changes);
        let body = if details.body_text().is_empty() {
            summary
        } else {
            format!("{}\n\n{summary}", details.body_text())
        };
        details = details.body(body);
        data.push(("partial_changes".into(), CborValue::Array(changes)));
    }
    Some(
        details
            .data(CborValue::Map(data))
            .into_cbor()
            .expect("valid patch diagnostic"),
    )
}

fn format_partial_summary(changes: &[AppliedChange]) -> String {
    let mut lines = vec!["Partial changes applied before failure:".to_owned()];
    for status in [
        ChangeStatus::Add,
        ChangeStatus::Modify,
        ChangeStatus::Delete,
    ] {
        for change in changes.iter().filter(|change| change.status == status) {
            lines.push(format!(
                "{} {}",
                change.status.short_name(),
                change.display_path
            ));
        }
    }
    lines.join("\n")
}

fn format_summary(changes: &[AppliedChange]) -> String {
    let mut lines = Vec::new();
    for status in [
        ChangeStatus::Add,
        ChangeStatus::Modify,
        ChangeStatus::Delete,
    ] {
        for change in changes.iter().filter(|change| change.status == status) {
            lines.push(format!(
                "{} {}",
                change.status.short_name(),
                change.display_path
            ));
        }
    }
    lines.join("\n")
}

fn render_path(path: &Path) -> String {
    escape_path_text(&path.display().to_string())
}

fn render_diagnostic(error: impl std::fmt::Display) -> String {
    escape_path_text(&error.to_string())
}

fn read_optional_file(path: &Path, world: &mut ShellWorld) -> Result<Option<String>, String> {
    match world.read_to_string_limited(path, MAX_SAFE_FILE_READ_BYTES) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == path_std_io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(render_diagnostic(error)),
    }
}

fn write_file_creating_parent(
    path: &Path,
    contents: &str,
    world: &mut ShellWorld,
) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        world.create_dir_all(parent)?;
    }
    world.write_file(path, contents.as_bytes())
}

fn resolve_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

/// Keep the original bytes together; only matching ignores the terminator.
fn source_lines(mut text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    while let Some(index) = text.find(['\r', '\n']) {
        let size = if text[index..].starts_with("\r\n") {
            2
        } else {
            1
        };
        let (line, rest) = text.split_at(index + size);
        lines.push(line);
        text = rest;
    }
    if !text.is_empty() {
        lines.push(text);
    }
    lines
}

fn derive_new_contents_from_chunks(
    path: &Path,
    original_contents: &str,
    chunks: &[UpdateChunk],
) -> Result<String, UpdateDiagnostic> {
    let lines = source_lines(original_contents);
    let bodies: Vec<_> = lines
        .iter()
        .map(|line| line.trim_end_matches(['\r', '\n']))
        .collect();
    let ending = match lines.first() {
        Some(line) if line.ends_with("\r\n") => "\r\n",
        Some(line) if line.ends_with('\r') => "\r",
        _ => "\n",
    };
    let replacements = compute_replacements(&bodies, path, chunks)?;
    let mut result = String::with_capacity(original_contents.len());
    let mut cursor = 0;
    // A final empty edit copies the untouched suffix through the same path.
    for (start, len, insertion) in replacements.into_iter().chain([(lines.len(), 0, &[][..])]) {
        for line in &lines[cursor..start] {
            result.push_str(line);
            if !line.ends_with(['\r', '\n']) {
                result.push_str(ending);
            }
        }
        cursor = start + len;
        for line in insertion {
            result.push_str(line);
            result.push_str(ending);
        }
    }
    Ok(result)
}

type Replacement<'a> = (usize, usize, &'a [String]);

/// Emit only changed spans. In particular, an insertion after the final
/// context line shares a position with other appends, in patch order.
fn changed_spans<'a>(
    start: usize,
    old_len: usize,
    new: &'a [String],
    context: &[(usize, usize)],
    replacements: &mut Vec<Replacement<'a>>,
) {
    let mut old_offset = 0;
    let mut new_offset = 0;
    for (old_end, new_end) in context
        .iter()
        .copied()
        .take_while(|&(i, j)| i < old_len && j < new.len())
        .chain([(old_len, new.len())])
    {
        if old_end != old_offset || new_end != new_offset {
            replacements.push((
                start + old_offset,
                old_end - old_offset,
                &new[new_offset..new_end],
            ));
        }
        old_offset = old_end + 1;
        new_offset = new_end + 1;
    }
}

fn compute_replacements<'a>(
    original_lines: &[&str],
    path: &Path,
    chunks: &'a [UpdateChunk],
) -> Result<Vec<Replacement<'a>>, UpdateDiagnostic> {
    let mut replacements = Vec::new();
    let mut line_index = 0usize;

    for chunk in chunks {
        if let Some(ctx_line) = &chunk.change_context {
            if let Some(idx) = seek_sequence(
                original_lines,
                std::slice::from_ref(ctx_line),
                line_index,
                false,
            ) {
                line_index = idx + 1;
            } else {
                return Err(UpdateDiagnostic::message(format!(
                    "Failed to find context '{}' in {}",
                    ctx_line,
                    render_path(path)
                )));
            }
        }

        if chunk.old_lines.is_empty() {
            replacements.push((original_lines.len(), 0, chunk.new_lines.as_slice()));
            continue;
        }

        let mut pattern = chunk.old_lines.as_slice();
        let mut new_slice = chunk.new_lines.as_slice();
        let mut found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);

        if found.is_none() && pattern.last().is_some_and(String::is_empty) {
            pattern = &pattern[..pattern.len() - 1];
            if new_slice.last().is_some_and(String::is_empty) {
                new_slice = &new_slice[..new_slice.len() - 1];
            }
            found = seek_sequence(original_lines, pattern, line_index, chunk.is_end_of_file);
        }

        if let Some(start_idx) = found {
            changed_spans(
                start_idx,
                pattern.len(),
                new_slice,
                &chunk.context,
                &mut replacements,
            );
            line_index = start_idx + pattern.len();
        } else {
            let rendered_path = render_path(path);
            return Err(UpdateDiagnostic {
                message: format!("Failed to find expected lines in {rendered_path}"),
                recovery_output: Some(bounded_context_mismatch_output(
                    &rendered_path,
                    &chunk.old_lines,
                )),
            });
        }
    }

    replacements.sort_by_key(|(start_idx, _, _)| *start_idx);
    Ok(replacements)
}

#[derive(Debug, Eq, PartialEq)]
/// Structured update-planning failure split into header and body content.
struct UpdateDiagnostic {
    /// Single-line diagnostic suitable for the provider-visible error header.
    message: String,
    /// Bounded multiline context intended for the provider-visible body.
    recovery_output: Option<String>,
}

impl UpdateDiagnostic {
    fn message(message: String) -> Self {
        Self {
            message,
            recovery_output: None,
        }
    }
}

fn bounded_context_mismatch_output(path: &str, expected_lines: &[String]) -> String {
    let path = truncate_utf8(path, MAX_CONTEXT_MISMATCH_PATH_BYTES, "...(path truncated)");
    let full = format!("Expected lines in {path}:\n{}", expected_lines.join("\n"));
    if full.len() <= MAX_CONTEXT_MISMATCH_DETAIL_BYTES {
        return full;
    }

    let marker = "\n...(context truncated)";
    let retained_bytes = MAX_CONTEXT_MISMATCH_DETAIL_BYTES.saturating_sub(marker.len());
    let retained_end = (0..=retained_bytes.min(full.len()))
        .rev()
        .find(|index| full.is_char_boundary(*index))
        .unwrap_or(0);
    format!("{}{marker}", &full[..retained_end])
}

fn truncate_utf8(value: &str, max_bytes: usize, marker: &str) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let retained_bytes = max_bytes.saturating_sub(marker.len());
    let retained_end = (0..=retained_bytes.min(value.len()))
        .rev()
        .find(|index| value.is_char_boundary(*index))
        .unwrap_or(0);
    format!("{}{marker}", &value[..retained_end])
}

fn seek_sequence(lines: &[&str], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start);
    }
    let last = lines.len().checked_sub(pattern.len())?;
    let first = if eof { start.max(last) } else { start };
    let find = |matches: fn(&str, &str) -> bool| {
        (first..=last).find(|&i| {
            lines[i..]
                .iter()
                .zip(pattern)
                .all(|(line, expected)| matches(line, expected))
        })
    };
    // Prefer a later exact match over an earlier approximate one.
    find(|a, b| a == b)
        .or_else(|| find(|a, b| a.trim_end() == b.trim_end()))
        .or_else(|| find(|a, b| a.trim() == b.trim()))
        .or_else(|| find(|a, b| folded(a).eq(folded(b))))
}

// Character equivalences from openai/codex rust-v0.174.0 (Apache-2.0),
// codex-rs/apply-patch/src/seek_sequence.rs. Compare without allocating.
fn folded(line: &str) -> impl Iterator<Item = char> + '_ {
    line.trim().chars().map(|ch| match ch {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        _ => ch,
    })
}

fn parse_patch(patch: &str) -> Result<Vec<Hunk>, String> {
    PatchParser::new(patch)?.parse()
}

// The Lark grammar guides generation; the parser enforces nonempty update
// hunks and chunks. Validate the sentinels before walking the body lines.
struct PatchParser<'a> {
    lines: Vec<&'a str>,
    index: usize,
}

impl<'a> PatchParser<'a> {
    fn new(patch: &'a str) -> Result<Self, String> {
        let mut lines: Vec<_> = patch.trim().lines().collect();
        // Codex accepts a literal heredoc from shell-trained callers.
        if matches!(lines.first(), Some(&"<<EOF" | &"<<'EOF'" | &"<<\"EOF\""))
            && lines.last().is_some_and(|line| line.ends_with("EOF"))
        {
            lines.pop();
            lines.remove(0);
        }
        if lines.first().map(|line| line.trim()) != Some("*** Begin Patch") {
            return Err("invalid patch: missing '*** Begin Patch' header".to_owned());
        }
        if lines.last().map(|line| line.trim()) != Some("*** End Patch") {
            return Err("invalid patch: missing '*** End Patch' footer".to_owned());
        }

        Ok(Self { lines, index: 1 })
    }

    fn parse(mut self) -> Result<Vec<Hunk>, String> {
        let mut hunks = Vec::new();
        while self.has_body_line() {
            // Codex accepts one repeated footer. Only recognize it between
            // hunks: an indented marker inside an update is context.
            if self.current_line().trim() == "*** End Patch"
                && self.lines[self.index + 1..self.lines.len() - 1]
                    .iter()
                    .all(|line| line.trim().is_empty())
            {
                break;
            }
            hunks.push(self.parse_hunk()?);
        }

        if hunks.is_empty() {
            return Err("invalid patch: no file operations found".to_owned());
        }
        Ok(hunks)
    }

    fn parse_hunk(&mut self) -> Result<Hunk, String> {
        let line = self.current_line().trim();
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            return self.parse_add(path);
        }
        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            return Ok(self.parse_delete(path));
        }
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            return self.parse_update(path);
        }

        Err(format!(
            "invalid patch operation: {}",
            escape_path_text(line)
        ))
    }

    fn parse_add(&mut self, path: &str) -> Result<Hunk, String> {
        self.advance();
        let mut contents = String::new();
        while self.has_body_line() && !self.current_line().trim_start().starts_with("*** ") {
            let Some(content) = self.current_line().strip_prefix('+') else {
                return Err(format!(
                    "invalid add-file line: {}",
                    escape_path_text(self.current_line())
                ));
            };
            contents.push_str(content);
            contents.push('\n');
            self.advance();
        }

        Ok(Hunk::Add {
            path: PathBuf::from(path),
            contents,
        })
    }

    fn parse_delete(&mut self, path: &str) -> Hunk {
        self.advance();
        Hunk::Delete {
            path: PathBuf::from(path),
        }
    }

    fn parse_update(&mut self, path: &str) -> Result<Hunk, String> {
        self.advance();
        let move_path = self.parse_move_path();
        let mut chunks = Vec::new();

        while self.has_body_line() && !self.current_line().starts_with("*** ") {
            chunks.push(self.parse_update_chunk(path, chunks.is_empty())?);
        }

        if chunks.is_empty() {
            return Err(format!(
                "Update File hunk for {} must contain at least one chunk",
                escape_path_text(path)
            ));
        }

        Ok(Hunk::Update {
            path: PathBuf::from(path),
            move_path,
            chunks,
        })
    }

    fn parse_move_path(&mut self) -> Option<PathBuf> {
        let mut destination = None;
        while self.has_body_line() {
            let line = self.current_line().trim_end();
            // Before a first chunk, Codex treats an EOF marker as a no-op.
            if line == "*** End of File" {
                self.advance();
            } else if destination.is_none()
                && let Some(dest) = line.strip_prefix("*** Move to: ")
            {
                destination = Some(PathBuf::from(dest));
                self.advance();
            } else {
                break;
            }
        }
        destination
    }

    fn parse_update_chunk(&mut self, path: &str, first: bool) -> Result<UpdateChunk, String> {
        // Codex lets the first chunk start directly with change lines.
        let change_context = if first && !self.current_line().starts_with("@@") {
            None
        } else {
            self.parse_update_header()?
        };
        let mut chunk = UpdateChunk {
            change_context,
            ..Default::default()
        };

        while self.has_body_line()
            && !self.current_line().starts_with("@@")
            && !self.current_line_is_patch_operation_boundary()
        {
            if self.current_line().trim_end() == "*** End of File" {
                chunk.is_end_of_file = true;
                self.advance();
                while self.has_body_line() && self.current_line().trim().is_empty() {
                    self.advance();
                }
                break;
            }
            self.parse_update_line(&mut chunk)?;
            self.advance();
        }

        if chunk.old_lines.is_empty() && chunk.new_lines.is_empty() {
            return Err(format!(
                "Update File hunk for {} must contain at least one line",
                escape_path_text(path)
            ));
        }

        Ok(chunk)
    }

    fn parse_update_header(&mut self) -> Result<Option<String>, String> {
        let header = self.current_line().trim_end();
        let change_context = if header == "@@" {
            None
        } else if let Some(context) = header.strip_prefix("@@ ") {
            Some(context.to_owned())
        } else {
            return Err(format!(
                "invalid update hunk header: {}",
                escape_path_text(header)
            ));
        };
        self.advance();
        Ok(change_context)
    }

    fn parse_update_line(&self, chunk: &mut UpdateChunk) -> Result<(), String> {
        let line = self.current_line();
        let mut chars = line.chars();
        match chars.next() {
            None | Some(' ') => {
                chunk
                    .context
                    .push((chunk.old_lines.len(), chunk.new_lines.len()));
                chunk.old_lines.push(chars.as_str().to_owned());
                chunk.new_lines.push(chars.as_str().to_owned());
            }
            Some('-') => chunk.old_lines.push(chars.as_str().to_owned()),
            Some('+') => chunk.new_lines.push(chars.as_str().to_owned()),
            _ => {
                return Err(format!(
                    "invalid update hunk line: {}",
                    escape_path_text(line)
                ));
            }
        }
        Ok(())
    }

    fn current_line(&self) -> &'a str {
        // After unwrapping a heredoc, Codex's streaming parser strips
        // one more CR beyond the one removed by str::lines.
        let line = self.lines[self.index];
        line.strip_suffix('\r').unwrap_or(line)
    }

    fn advance(&mut self) {
        self.index += 1;
    }

    fn has_body_line(&self) -> bool {
        self.index + 1 < self.lines.len()
    }

    fn current_line_is_patch_operation_boundary(&self) -> bool {
        self.current_line().starts_with("*** ")
            && self.current_line().trim_end() != "*** End of File"
    }
}

#[cfg(test)]
mod tests;
