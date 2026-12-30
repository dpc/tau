//! Attachment-local admission and presentation for interactive bang commands.

use std::collections::VecDeque;

use tau_cli_term::BlockId;
use tau_proto::{AgentId, ShellCommandId};
use tau_shell_interaction::{Client, Request};

use super::EventRenderer;
use crate::shell_submission::ShellSubmission;
use crate::tool_render::render_queued_shell_block;

/// Waiting invocations and at most one active execution submitted by this UI.
///
/// Serialize primarily to simplify terminal redraws: these submissions should
/// have only one streaming shell block at a time. Observed work from other
/// attachments and provider tool calls do not occupy this slot.
#[derive(Default)]
pub(super) struct InteractiveShellQueue {
    /// Execute correlation owned by this attachment. Silence never frees it.
    active: Option<String>,
    /// FIFO of validated invocations bound to their original recipients.
    waiting: VecDeque<WaitingShell>,
    /// Set once this attachment loses its harness connection.
    closed: bool,
}

struct WaitingShell {
    /// Original syntax and executor identity, resolved at submission.
    submission: ShellSubmission,
    /// Original selected agent, or the agent created for this submission.
    agent_id: Option<AgentId>,
    /// A live row in the current transcript, never in a saved snapshot.
    row: Option<BlockId>,
}

impl EventRenderer {
    /// Admit a shell submission without consulting the current editor or view.
    pub(crate) fn enqueue_interactive_shell(
        &mut self,
        submission: ShellSubmission,
        agent_id: Option<AgentId>,
    ) -> Result<(), &'static str> {
        if self.interactive_shell.closed {
            return Err("shell command was not sent: attachment disconnected");
        }
        self.interactive_shell.waiting.push_back(WaitingShell {
            submission,
            agent_id,
            row: None,
        });
        Ok(())
    }

    /// Whether dispatch has local work, avoiding a client lock on idle frames.
    pub(crate) fn has_waiting_interactive_shell(&self) -> bool {
        !self.interactive_shell.waiting.is_empty()
    }

    /// Register the next invocation only after the previous one settles.
    pub(crate) fn start_next_interactive_shell(
        &mut self,
        client: &mut Client,
    ) -> Option<Result<Request, String>> {
        if self
            .interactive_shell
            .active
            .as_deref()
            .is_some_and(|id| client.execution_pending(id))
        {
            return None;
        }
        self.interactive_shell.active = None;
        let next = self.interactive_shell.waiting.pop_front()?;
        if let Some(row) = next.row {
            self.resources.handle.remove_block(row);
            self.resources.handle.redraw();
        }
        let request = client.start_execution(next.submission.command, next.agent_id);
        if let Ok(request) = &request {
            self.interactive_shell.active = Some(request.context.request_id.clone());
        }
        Some(request)
    }

    /// Show waiting invocations above the editor in their submission order.
    pub(crate) fn show_interactive_shell_queue(&mut self) {
        let handle = &self.resources.handle;
        let mut changed = false;
        for entry in &mut self.interactive_shell.waiting {
            if entry.row.is_none() {
                let block = render_queued_shell_block(
                    &self.resources.theme,
                    entry.submission.command.line(),
                );
                let row = handle.new_block("shell-queued", block);
                handle.push_above_active(row);
                entry.row = Some(row);
                changed = true;
            }
        }
        if changed {
            handle.redraw();
        }
    }

    /// Place the running row above waiting rows in the selected transcript.
    pub(super) fn place_running_shell_row(&self, command_id: &ShellCommandId, row: BlockId) {
        let handle = &self.resources.handle;
        // Waiting rows belong to the selected output. A detached transcript
        // can independently allocate the same block IDs.
        if !handle.is_detached()
            && self.interactive_shell.active.as_deref() == Some(command_id.as_str())
            && self.has_waiting_interactive_shell()
        {
            handle.push_above_active_before_any(
                row,
                self.interactive_shell
                    .waiting
                    .iter()
                    .filter_map(|entry| entry.row),
            );
        } else {
            handle.push_above_active(row);
        }
    }

    /// Cancel undispatched work addressed to the same target as the interrupt.
    pub(crate) fn cancel_waiting_interactive_shell(&mut self, agent_id: Option<&AgentId>) -> usize {
        let before = self.interactive_shell.waiting.len();
        let handle = &self.resources.handle;
        self.interactive_shell.waiting.retain(|entry| {
            if entry.agent_id.as_ref() != agent_id {
                return true;
            }
            if let Some(row) = entry.row {
                handle.remove_block(row);
            }
            false
        });
        let removed = before - self.interactive_shell.waiting.len();
        if removed != 0 {
            handle.redraw();
        }
        removed
    }

    /// Remove attachment-local rows before storing or replacing a transcript.
    pub(super) fn hide_interactive_shell_queue(&mut self) {
        for entry in &mut self.interactive_shell.waiting {
            if let Some(row) = entry.row.take() {
                self.resources.handle.remove_block(row);
            }
        }
    }

    /// Drop undispatched work when the submitting attachment loses its uplink.
    pub(crate) fn close_interactive_shell_queue(&mut self) -> usize {
        self.hide_interactive_shell_queue();
        self.interactive_shell.closed = true;
        let count = self.interactive_shell.waiting.len();
        self.interactive_shell.waiting.clear();
        if count != 0 {
            self.resources.handle.redraw();
        }
        count
    }
}
