//! External editing without interpreting the file as a prompt or text.

use std::path::Path;
use std::process::Command;

use super::{ExternalProgramError, ExternalResumeGuard, HighTerm, run_prompt_edit_command};

impl HighTerm {
    /// Opens a local file with the startup-resolved editor, leaving prompt
    /// state untouched. Returns false on a nonzero editor exit. Unconfirmed
    /// foreground ownership requires the caller to exit this attachment without
    /// resuming.
    pub fn edit_file(&self, path: &Path) -> Result<bool, ExternalProgramError> {
        let editor = self
            .external_editor
            .as_deref()
            .ok_or_else(|| "No editor found; set EDITOR or VISUAL".to_owned())?;
        let mut command = file_editor_command(editor, path);
        self.term
            .pause_for_external()
            .map_err(|error| format!("could not release terminal: {error}"))?;
        let guard = ExternalResumeGuard::new(|| self.term.resume_after_external());
        let result = run_prompt_edit_command(&mut command);
        if result
            .as_ref()
            .is_err_and(super::BoundedCommandError::is_foreground_ownership_unconfirmed)
        {
            guard.disarm();
            return result.map(|output| output.is_some()).map_err(Into::into);
        }
        guard
            .finish()
            .map_err(|error| format!("could not resume terminal after editor: {error}"))?;
        result.map(|output| output.is_some()).map_err(Into::into)
    }
}

/// Uses the same shell/editor convention as prompt editing, with the literal
/// file path supplied only through a quoted environment expansion.
fn file_editor_command(editor: &str, path: &Path) -> Command {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("exec $TAU_EDITOR \"$TAU_ARTIFACT_PATH\"")
        .env("TAU_EDITOR", editor)
        .env("TAU_ARTIFACT_PATH", path);
    command
}

#[cfg(test)]
mod tests;
