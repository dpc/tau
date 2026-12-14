//! Render live and replayed user shell command events.

use tau_cli_term::RendererDeliveryId;
use tau_proto::{Event, UnixMicros};

use super::{EventRenderer, PreparedRendererEvent, ShellBlockState};
use crate::chat::cold_attach_stager::ShellStartPresentation;
use crate::tool_render::render_shell_block;

impl EventRenderer {
    /// Route shell starts, progress, and completions into their transcript
    /// rows.
    pub(super) fn handle_shell_events(&mut self, event: &Event) -> bool {
        match event {
            Event::UiShellCommand(cmd) => {
                self.handle_ui_shell_command(cmd);
                true
            }
            Event::ShellCommandProgress(progress) => {
                self.handle_shell_command_progress(progress);
                true
            }
            Event::ShellCommandFinished(finished) => {
                self.handle_shell_command_finished(finished);
                true
            }
            _ => false,
        }
    }

    fn shell_running_label(include_in_context: bool) -> String {
        if include_in_context {
            "running [agent_visible]".to_owned()
        } else {
            "running".to_owned()
        }
    }

    fn handle_ui_shell_command(&mut self, cmd: &tau_proto::UiShellCommand) {
        // Create a running block now; the harness will echo progress and a
        // finished event back to us via the bus. Both bangs render the same;
        // the context bit just labels the suffix.
        let label = Self::shell_running_label(cmd.include_in_context);
        let block = render_shell_block(&self.resources.theme, &cmd.command, "", Some(&label));
        let block_id = self
            .resources
            .handle
            .new_block(format!("shell-command:{}", cmd.command_id), block);
        self.place_running_shell_row(&cmd.command_id, block_id);
        self.resources.handle.redraw();
        self.transcript.runtime.shell_blocks.insert(
            cmd.command_id.clone(),
            ShellBlockState {
                block_id,
                command: cmd.command.clone(),
                include_in_context: cmd.include_in_context,
                output: String::new(),
            },
        );
    }

    fn handle_shell_command_progress(&mut self, progress: &tau_proto::ShellCommandProgress) {
        if let Some(state) = self
            .transcript
            .runtime
            .shell_blocks
            .get_mut(&progress.command_id)
        {
            state.output.push_str(&progress.chunk);
            let label = Self::shell_running_label(state.include_in_context);
            let block = render_shell_block(
                &self.resources.theme,
                &state.command,
                &state.output,
                Some(&label),
            );
            self.resources.handle.set_block(state.block_id, block);
            self.resources.handle.redraw();
        }
    }

    fn handle_shell_command_finished(&mut self, finished: &tau_proto::ShellCommandFinished) {
        if self
            .session
            .standalone_shell_terminals
            .remove(&finished.command_id)
        {
            let suffix = Self::shell_finished_suffix(finished, finished.include_in_context);
            let block = render_shell_block(
                &self.resources.theme,
                &finished.command,
                &finished.output,
                Some(&suffix),
            );
            self.resources.handle.print_output("shell-finished", block);
            return;
        }
        let include_in_context = if let Some(state) = self
            .transcript
            .runtime
            .shell_blocks
            .remove(&finished.command_id)
        {
            // Use the final, post-truncation output from the extension rather
            // than our potentially incomplete streaming buffer.
            self.resources.handle.remove_block(state.block_id);
            state.include_in_context
        } else {
            // Session replay may contain only the durable terminal event.
            // Render it from the self-contained payload instead of
            // dropping it.
            finished.include_in_context
        };
        let suffix = Self::shell_finished_suffix(finished, include_in_context);
        let block = render_shell_block(
            &self.resources.theme,
            &finished.command,
            &finished.output,
            Some(&suffix),
        );
        self.resources.handle.print_output("shell-finished", block);
        self.event_owners.shell_agents.remove(&finished.command_id);
    }

    /// Route one historical shell terminal normally while bypassing active-id
    /// correlation for this synchronous delivery only.
    pub(crate) fn handle_standalone_socket_shell_finished(
        &mut self,
        finished: &tau_proto::ShellCommandFinished,
        recorded_at: UnixMicros,
        delivery_id: RendererDeliveryId,
    ) {
        let event = Event::ShellCommandFinished(finished.clone());
        self.session
            .standalone_shell_terminals
            .insert(finished.command_id.clone());
        let prepared = PreparedRendererEvent::new(&event);
        self.learn_agent_metadata(&prepared);
        tracing::trace!(
            target: "tau_cli::frontend_progress",
            delivery_id = delivery_id.get(),
            event = %event.name(),
            "routing standalone historical shell terminal"
        );
        if let Some(target) = finished.target_agent_id.as_ref()
            && self.selection.displayed_agent_id.as_ref() != Some(target)
        {
            self.handle_recorded_at_for_hidden_agent(&prepared, recorded_at, target.clone());
        } else {
            self.handle_recorded_at_for_visible_agent(&prepared, recorded_at);
        }
        self.update_agent_in_progress();
    }

    /// Remove starts shown before catch-up that the authoritative running-route
    /// snapshot did not confirm.
    pub(crate) fn abandon_shell_starts(&mut self, starts: &[ShellStartPresentation]) {
        for start in starts {
            let command_id = &start.command_id;
            for pending in self.discovery.pending_initial_discovery.values_mut() {
                pending.retain(|deferred| {
                    let Some(event) = deferred.ordinary_event() else {
                        return true;
                    };
                    !matches!(event, Event::UiShellCommand(command)
                        if command.command_id == *command_id
                            && command.target_agent_id == start.target_agent_id)
                });
            }
            if start.target_agent_id.is_none() {
                let agent_ids = self
                    .selection
                    .agents_ui_state
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                for agent_id in agent_ids {
                    if let Some(mut state) = self.selection.agents_ui_state.remove(&agent_id) {
                        if let Some(shell) =
                            state.transcript.runtime.shell_blocks.remove(command_id)
                        {
                            self.resources
                                .handle
                                .select_detached(std::mem::take(&mut state.output));
                            self.resources.handle.remove_block(shell.block_id);
                            state.output = self.resources.handle.take_detached();
                        }
                        self.selection.agents_ui_state.insert(agent_id, state);
                    }
                }
                let mut no_agent = std::mem::take(&mut self.selection.no_agent_ui_state);
                if let Some(shell) = no_agent.transcript.runtime.shell_blocks.remove(command_id) {
                    self.resources
                        .handle
                        .select_detached(std::mem::take(&mut no_agent.output));
                    self.resources.handle.remove_block(shell.block_id);
                    no_agent.output = self.resources.handle.take_detached();
                }
                self.selection.no_agent_ui_state = no_agent;
            }
            if start
                .target_agent_id
                .as_ref()
                .is_some_and(|target| self.selection.displayed_agent_id.as_ref() != Some(target))
            {
                if let Some(target) = start.target_agent_id.as_ref()
                    && let Some(mut state) = self.selection.agents_ui_state.remove(target)
                {
                    if let Some(shell) = state.transcript.runtime.shell_blocks.remove(command_id) {
                        self.resources
                            .handle
                            .select_detached(std::mem::take(&mut state.output));
                        self.resources.handle.remove_block(shell.block_id);
                        state.output = self.resources.handle.take_detached();
                    }
                    self.selection.agents_ui_state.insert(target.clone(), state);
                }
                self.event_owners.shell_agents.remove(command_id);
                continue;
            }
            if let Some(state) = self.transcript.runtime.shell_blocks.remove(command_id) {
                self.resources.handle.remove_block(state.block_id);
            }
            self.event_owners.shell_agents.remove(command_id);
        }
        if !starts.is_empty() {
            self.resources.handle.redraw();
        }
    }

    fn shell_finished_suffix(
        finished: &tau_proto::ShellCommandFinished,
        include_in_context: bool,
    ) -> String {
        let suffix = if finished.cancelled {
            "cancelled".to_owned()
        } else {
            match finished.exit_code {
                Some(code) => format!("[exit {code}]"),
                None => "[exit unknown]".to_owned(),
            }
        };
        if include_in_context {
            format!("{suffix} [agent_visible]")
        } else {
            suffix
        }
    }
}
