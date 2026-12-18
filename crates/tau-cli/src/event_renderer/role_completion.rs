//! Role and model command completions from harness metadata.

use std::collections::HashMap;
use std::sync as path_std_sync;

use super::{EventRenderer, effort_completion};

/// Role settings used for command completions and status fallbacks.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct RoleCompletionDetails {
    model: Option<String>,
    effort: Option<String>,
    verbosity: Option<String>,
    thinking_summary: Option<String>,
    service_tier: Option<String>,
    tools: Option<String>,
    enable_tool_groups: Option<String>,
    disable_tool_groups: Option<String>,
    enable_tools: Option<String>,
    disable_tools: Option<String>,
    inference_compaction: Option<String>,
    compactions: Option<String>,
    role_description: Option<String>,
}

impl RoleCompletionDetails {
    fn from_role_info(role: &tau_proto::HarnessRoleInfo) -> Self {
        let mut details = role
            .details
            .as_ref()
            .map(Self::from_structured_details)
            .unwrap_or_else(|| Self::from_description(&role.description));
        details.role_description = role.role_description.clone();
        details
    }

    fn from_structured_details(details: &tau_proto::HarnessRoleDetails) -> Self {
        if details.model.is_none() {
            return Self::default();
        }

        Self {
            model: details.model.as_ref().map(ToString::to_string),
            effort: Some(details.params.effort.to_string()),
            verbosity: Some(details.params.verbosity.to_string()),
            thinking_summary: Some(details.params.thinking_summary.to_string()),
            service_tier: details
                .params
                .service_tier
                .map(|tier| tier.as_str().to_owned()),
            tools: details.tools.as_ref().map(|tools| join_names(tools)),
            enable_tool_groups: (!details.enable_tool_groups.is_empty())
                .then(|| join_names(&details.enable_tool_groups)),
            disable_tool_groups: (!details.disable_tool_groups.is_empty())
                .then(|| join_names(&details.disable_tool_groups)),
            enable_tools: (!details.enable_tools.is_empty())
                .then(|| join_names(&details.enable_tools)),
            disable_tools: (!details.disable_tools.is_empty())
                .then(|| join_names(&details.disable_tools)),
            inference_compaction: details.inference_compaction.clone(),
            compactions: (!details.compactions.is_empty()).then(|| details.compactions.join(",")),
            role_description: None,
        }
    }

    fn from_description(description: &str) -> Self {
        let mut details = Self {
            model: None,
            effort: None,
            verbosity: None,
            thinking_summary: None,
            service_tier: None,
            tools: None,
            enable_tool_groups: None,
            disable_tool_groups: None,
            enable_tools: None,
            disable_tools: None,
            inference_compaction: None,
            compactions: None,
            role_description: None,
        };

        if description == "no model" {
            return details;
        }

        for part in description.split(',').map(str::trim) {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            match key {
                "model" => details.model = Some(value.to_owned()),
                "effort" => details.effort = Some(value.to_owned()),
                "verbosity" => details.verbosity = Some(value.to_owned()),
                "thinking-summary" => details.thinking_summary = Some(value.to_owned()),
                "service-tier" => details.service_tier = Some(value.to_owned()),
                "tools" => details.tools = Some(value.to_owned()),
                "enable-tool-groups" => details.enable_tool_groups = Some(value.to_owned()),
                "disable-tool-groups" => details.disable_tool_groups = Some(value.to_owned()),
                "enable-tools" => details.enable_tools = Some(value.to_owned()),
                "disable-tools" => details.disable_tools = Some(value.to_owned()),
                "inference-compaction" => {
                    details.inference_compaction = Some(value.to_owned());
                }
                "compactions" => details.compactions = Some(value.to_owned()),
                _ => {}
            }
        }

        details
    }

    fn completion_description(&self, include_tool_details: bool) -> String {
        let mut parts = Vec::new();
        if let Some(model) = self.model.as_deref() {
            parts.push(model.to_owned());
        }
        if let Some(effort) = self.effort.as_deref() {
            parts.push(format!("e={effort}"));
        }
        // Terminal completion rows have a strict horizontal budget; do not add
        // unrelated role metadata before this branch's compact `:role` fields.
        if include_tool_details {
            if let Some(service_tier) = self.service_tier.as_deref() {
                parts.push(format!("st={service_tier}"));
            }
            if let Some(inference_compaction) = self.inference_compaction.as_deref() {
                parts.push(format!("inference-compaction={inference_compaction}"));
            }
            if let Some(tools) = self.tools.as_deref() {
                parts.push(format!("tools={tools}"));
            }
            if let Some(enable_tool_groups) = self.enable_tool_groups.as_deref() {
                parts.push(format!("etg={enable_tool_groups}"));
            }
            if let Some(disable_tool_groups) = self.disable_tool_groups.as_deref() {
                parts.push(format!("dtg={disable_tool_groups}"));
            }
            if let Some(enable_tools) = self.enable_tools.as_deref() {
                parts.push(format!("et={enable_tools}"));
            }
            if let Some(disable_tools) = self.disable_tools.as_deref() {
                parts.push(format!("dt={disable_tools}"));
            }
        }
        let mut summary = if parts.is_empty() {
            "no model".to_owned()
        } else {
            parts.join(" ")
        };
        if let Some(description) = self.role_description.as_deref() {
            let description = description.trim();
            if !description.is_empty() {
                summary.push_str(" — ");
                summary.push_str(description);
            }
        }
        summary
    }

    fn current_description(&self, field: &str) -> String {
        match field {
            "model" => self.model.as_deref().unwrap_or("unset").to_owned(),
            "effort" => self.effort.as_deref().unwrap_or("unset").to_owned(),
            "verbosity" => self.verbosity.as_deref().unwrap_or("unset").to_owned(),
            "thinking-summary" => self
                .thinking_summary
                .as_deref()
                .unwrap_or("unset")
                .to_owned(),
            "service-tier" => self.service_tier.as_deref().unwrap_or("unset").to_owned(),
            "tools" => self.tools.as_deref().unwrap_or("unset").to_owned(),
            "enable-tool-groups" => self
                .enable_tool_groups
                .as_deref()
                .unwrap_or("unset")
                .to_owned(),
            "disable-tool-groups" => self
                .disable_tool_groups
                .as_deref()
                .unwrap_or("unset")
                .to_owned(),
            "enable-tools" => self.enable_tools.as_deref().unwrap_or("unset").to_owned(),
            "disable-tools" => self.disable_tools.as_deref().unwrap_or("unset").to_owned(),
            "inference-compaction" => self
                .inference_compaction
                .as_deref()
                .unwrap_or("unset")
                .to_owned(),
            "compactions" => self.compactions.as_deref().unwrap_or("unset").to_owned(),
            _ => "unset".to_owned(),
        }
    }
}

fn role_value_completion(setting: &str, value: &str) -> tau_cli_term::CompletionItem {
    if setting == "effort" {
        return effort_completion::value(value, "clear this role setting");
    }
    let description = match (setting, value) {
        (_, "reset") => "clear this role setting",
        ("verbosity", "low") => "terse responses",
        ("verbosity", "medium") => "normal responses",
        ("verbosity", "high") => "detailed responses",
        ("thinking-summary", "off") => "hide thinking summaries",
        ("thinking-summary", "auto") => "provider default summaries",
        ("thinking-summary", "concise") => "short thinking summaries",
        ("thinking-summary", "detailed") => "detailed thinking summaries",
        ("service-tier", "fast") => "use fast service tier",
        ("service-tier", "flex") => "use flex service tier",
        _ => "",
    };
    tau_cli_term::CompletionItem::new(value, description)
}

fn join_names<T: ToString>(names: &[T]) -> String {
    names
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("|")
}
fn role_completion_matches(value: &str, needle: &str) -> bool {
    needle.is_empty() || value.starts_with(needle) || value.contains(needle)
}

fn empty_role_completion_details() -> RoleCompletionDetails {
    RoleCompletionDetails {
        model: None,
        effort: None,
        verbosity: None,
        thinking_summary: None,
        service_tier: None,
        tools: None,
        enable_tool_groups: None,
        disable_tool_groups: None,
        enable_tools: None,
        disable_tools: None,
        inference_compaction: None,
        compactions: None,
        role_description: None,
    }
}

fn role_setting_completions(
    details: &RoleCompletionDetails,
    needle: &str,
) -> Vec<tau_cli_term::CompletionItem> {
    [
        ("delete", "delete this runtime role/override".to_owned()),
        ("model", details.current_description("model")),
        ("effort", details.current_description("effort")),
        ("verbosity", details.current_description("verbosity")),
        (
            "thinking-summary",
            details.current_description("thinking-summary"),
        ),
        ("service-tier", details.current_description("service-tier")),
        ("tools", details.current_description("tools")),
        (
            "enable-tool-groups",
            details.current_description("enable-tool-groups"),
        ),
        (
            "disable-tool-groups",
            details.current_description("disable-tool-groups"),
        ),
        ("enable-tools", details.current_description("enable-tools")),
        (
            "disable-tools",
            details.current_description("disable-tools"),
        ),
    ]
    .into_iter()
    .filter(|(value, _)| role_completion_matches(value, needle))
    .map(|(value, desc)| tau_cli_term::CompletionItem::new(value, desc))
    .collect()
}

fn role_setting_value_completions(
    setting: &str,
    needle: &str,
) -> Vec<tau_cli_term::CompletionItem> {
    let values: &[&str] = match setting {
        "model"
        | "tools"
        | "enable-tool-groups"
        | "disable-tool-groups"
        | "enable-tools"
        | "disable-tools" => &["reset"],
        "effort" => &[
            "reset",
            "provider_default",
            "disabled",
            "0.0",
            "0.25",
            "0.5",
            "0.75",
            "1.0",
            "increase:0.25",
            "decrease:0.25",
        ],
        "verbosity" => &["reset", "low", "medium", "high"],
        "thinking-summary" => &["reset", "off", "auto", "concise", "detailed"],
        "service-tier" => &["reset", "fast", "flex"],
        _ => &[],
    };
    values
        .iter()
        .copied()
        .filter(|value| role_completion_matches(value, needle))
        .map(|value| role_value_completion(setting, value))
        .collect()
}

fn role_command_completions(
    role_items: &[(tau_cli_term::CompletionItem, RoleCompletionDetails)],
    models: &[tau_proto::ModelId],
    args: &[&str],
) -> Vec<tau_cli_term::CompletionItem> {
    match args.len() {
        1 => role_items
            .iter()
            .filter(|(item, _)| role_completion_matches(&item.value, args[0]))
            .map(|(item, _)| item.clone())
            .collect(),
        2 => {
            let details = role_items
                .iter()
                .find(|(item, _)| item.value == args[0])
                .map(|(_, details)| details.clone())
                .unwrap_or_else(empty_role_completion_details);
            role_setting_completions(&details, args[1])
        }
        3 => {
            let mut choices = role_setting_value_completions(args[1], args[2]);
            if args[1] == "model" {
                choices.extend(models.iter().filter_map(|model| {
                    let value = model.to_string();
                    role_completion_matches(&value, args[2])
                        .then(|| role_value_completion("model", &value))
                }));
            }
            choices
        }
        _ => Vec::new(),
    }
}

impl EventRenderer {
    /// Refreshes the model list used by command completion.
    pub(super) fn handle_harness_models_available(
        &mut self,
        models: &tau_proto::HarnessModelsAvailable,
    ) {
        if let Ok(mut choices) = self.role.model_choices.lock() {
            *choices = models.models.clone();
        }
        let model_items: Vec<tau_cli_term::CompletionItem> = models
            .models
            .iter()
            .map(|model| tau_cli_term::CompletionItem::new(model.to_string(), "agent model"))
            .collect();
        self.resources
            .completion_data
            .set_arg_completions(tau_cli_term::CommandName::new(":model"), model_items);
    }

    /// Refreshes role metadata and its command completion entries.
    pub(super) fn handle_harness_roles_available(
        &mut self,
        roles: &tau_proto::HarnessRolesAvailable,
    ) {
        let role_defaults: HashMap<String, RoleCompletionDetails> = roles
            .roles
            .iter()
            .map(|r| (r.name.clone(), RoleCompletionDetails::from_role_info(r)))
            .collect();
        let role_items = Self::role_completion_items(roles, &role_defaults, false);
        if let Ok(mut available) = self.role.roles_available.lock() {
            *available = roles.roles.iter().map(|r| r.name.clone()).collect();
        }
        if let Ok(mut available) = self.role.role_groups_available.lock() {
            *available = roles.groups.clone();
        }
        self.refresh_skill_prospective_role();
        if let Ok(mut prompts) = self.role.custom_prompts.lock() {
            *prompts = roles.custom_prompts.clone();
        }
        let prompt_items = roles
            .custom_prompts
            .iter()
            .map(|prompt| tau_cli_term::CompletionItem::plain(prompt.id.clone()))
            .collect();
        self.resources.completion_data.set_arg_completions(
            tau_cli_term::CommandName::new(crate::chat::PROMPT_IMPORT_TEMPLATE),
            prompt_items,
        );
        let new_agent_role_items = Self::role_completion_items(roles, &role_defaults, true)
            .iter()
            .map(|(item, _)| item.clone())
            .collect::<Vec<_>>();
        self.resources
            .completion_data
            .set_arg_completions(tau_cli_term::CommandName::new(":new"), new_agent_role_items);
        self.role.role_defaults = role_defaults;
        if self.role.current_role.is_some() && self.transcript.runtime.model_status_block.is_some()
        {
            self.render_model_status();
        }
        let models = self.role.model_choices.clone();
        let completer: tau_cli_term::ArgCompleter = path_std_sync::Arc::new(move |args| {
            let models = models
                .lock()
                .map(|models| models.clone())
                .unwrap_or_default();
            role_command_completions(&role_items, &models, args)
        });
        self.resources
            .completion_data
            .set_arg_completer(tau_cli_term::CommandName::new(":role"), completer);
    }

    fn role_completion_items(
        roles: &tau_proto::HarnessRolesAvailable,
        role_defaults: &HashMap<String, RoleCompletionDetails>,
        include_tool_details: bool,
    ) -> Vec<(tau_cli_term::CompletionItem, RoleCompletionDetails)> {
        roles
            .roles
            .iter()
            .filter_map(|role| {
                let details = role_defaults.get(&role.name)?.clone();
                Some((
                    tau_cli_term::CompletionItem::new(
                        &role.name,
                        details.completion_description(include_tool_details),
                    ),
                    details,
                ))
            })
            .collect()
    }

    /// Returns the current role’s default reasoning selection.
    pub(super) fn role_default_effort(&self) -> Option<tau_proto::ReasoningSelection> {
        let role = self.role.current_role.as_deref()?;
        self.role
            .role_defaults
            .get(role)?
            .effort
            .as_deref()?
            .parse::<tau_proto::ReasoningIntent>()
            .ok()
            .map(|requested| tau_proto::ReasoningSelection {
                requested,
                effective: tau_proto::EffectiveReasoningEffort::ProviderDefault(None),
            })
    }

    /// Returns the current role’s default verbosity.
    pub(super) fn role_default_verbosity(&self) -> Option<tau_proto::Verbosity> {
        let role = self.role.current_role.as_deref()?;
        self.role
            .role_defaults
            .get(role)?
            .verbosity
            .as_deref()?
            .parse()
            .ok()
    }
}

#[cfg(test)]
mod tests;
