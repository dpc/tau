//! Frozen skill completion and initialization-summary projections.

use super::*;

impl EventRenderer {
    /// Print one initialization discovery summary into the active transcript.
    pub(super) fn print_agent_context_initialized(
        &mut self,
        initialized: &tau_proto::HarnessAgentContextInitialized,
    ) {
        self.retain_diagnostic_block(
            "agent-context-initialized",
            tau_proto::NoticeLevel::Info,
            DiagnosticProjection::AgentContextInitialized {
                event: initialized.clone(),
                unadvertised_count: self
                    .resources
                    .skill_state
                    .unadvertised_count(&initialized.listed_skills),
            },
        );
    }

    /// Complete prospective skills using the same local role override and
    /// harness default as creation, and the exact configured group.
    pub(crate) fn skill_arg_completer(
        &self,
        staged_role: Arc<Mutex<Option<String>>>,
    ) -> tau_cli_term::ArgCompleter {
        let default_role = self.current_role_state();
        let groups = self.role_groups_available();
        self.resources.skill_state.arg_completer(move || {
            let staged_role = crate::locked(&staged_role).clone();
            let role = staged_role
                .or_else(|| default_role.lock().ok().and_then(|role| role.clone()))
                .unwrap_or_else(|| crate::ui_prompt::DEFAULT_AGENT_ROLE.to_owned());
            let group = crate::locked(&groups)
                .iter()
                .find(|group| group.roles.contains(&role))
                .map(|group| group.name.clone())
                .unwrap_or_else(|| role.clone());
            (role, group)
        })
    }
}
