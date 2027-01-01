//! Verbatim whole-file writes with the same atomic publication as edit.

use std::path::Path;

use tau_proto::CborValue;

use super::edit::{create_missing_parent_dirs, edit_display_payload, read_original_or_empty};
use super::world::{ShellWorld, final_write_path};
use crate::argument::argument_text;
use crate::display::{ToolFailure, ToolOutput, ok_display};

/// Write the supplied UTF-8 bytes without editing line endings or BOM.
pub(super) fn write_file(
    arguments: &CborValue,
    world: &mut ShellWorld,
) -> Result<ToolOutput, ToolFailure> {
    let path = argument_text(arguments, "path")?;
    let content = argument_text(arguments, "content")?;
    let target =
        final_write_path(Path::new(&path)).map_err(|error| ToolFailure::new(error.to_string()))?;
    let (original, created) = read_original_or_empty(&target, &path, world)?;
    let changed = created || original != content.as_bytes();
    if changed {
        create_missing_parent_dirs(&target, &path, world)?;
        world
            .write_file(&target, content.as_bytes())
            .map_err(|error| ToolFailure::new(error.to_string()).with_args(&path))?;
    }

    let mut display = ok_display(path);
    display.payload = edit_display_payload(&original, content.as_bytes(), changed);
    let result = tau_proto::ToolOutput::new()
        .custom_header("created", created.to_string())
        .custom_header("changed", changed.to_string())
        .custom_header("total_bytes", content.len().to_string())
        .data(tau_proto::json_to_cbor(&serde_json::json!({
            "created":created,"changed":changed,"total_bytes":content.len()
        })))
        .into_cbor()
        .expect("valid write receipt");
    Ok(ToolOutput {
        result,
        provider_content: Vec::new(),
        display,
    })
}
