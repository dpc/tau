//! Process-local presentation of tool changes. This is never grant authority.
use std::collections::{BTreeMap, BTreeSet};

use tau_config::settings::{CodemodeSelection, Interpreter};
use tau_proto::{
    AgentHead, ContextBlock, ContextItem, ContextRole, MessageItem, ModelId, PromptContext,
    SemanticEnvelope, ToolDefinition, ToolGroupName, ToolName, ToolSpec,
};

/// Nested declarations and their presentation. Only real registrations
/// participate in template capability checks.
#[derive(Clone, Debug, Default)]
pub(super) struct ExecCatalog {
    pub(super) aliases: BTreeMap<String, ExecCatalogEntry>,
    pub(super) interpreter: Interpreter,
    pub(super) discovery: Option<String>,
    pub(super) media: String,
}

/// A nested declaration and the registration identity used to detect changes.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ExecCatalogEntry {
    pub(super) signature: String,
    pub(super) connection: tau_proto::ConnectionId,
    pub(super) spec: ToolSpec,
    pub(super) group: Option<ToolGroupName>,
}

#[derive(Clone, Debug)]
pub(super) struct Baseline {
    pub(super) full: String,
    pub(super) display: String,
    pub(super) media: String,
}

/// A single agent's provider window. Only the first declarations and the
/// notices stay pinned. Invocation validation always uses the live projection.
#[derive(Debug, Clone)]
pub(crate) struct CatalogWindow {
    /// Selected role, model and interpreter at the baseline.
    pub(super) route: (String, ModelId, CodemodeSelection),
    /// Last materialized head, to detect branch changes.
    pub(super) head: AgentHead,
    /// Number of original blocks already represented, excluding notices.
    blocks: usize,
    /// Initial system-template catalog input.
    pub(super) baseline: Baseline,
    /// Hosted tool selection cannot be pinned as an ordinary schema.
    pub(super) hosted: Vec<tau_proto::HostedToolDefinition>,
    /// Whether direct schemas can be updated inside this window.
    pub(super) incremental: bool,
    /// Static declarations for backends without incremental tools.
    declarations: Vec<ToolDefinition>,
    /// Latest direct and nested surfaces by visible name.
    direct: BTreeMap<String, ToolDefinition>,
    exec: ExecCatalog,
    /// Synthetic blocks and their offsets in the original history.
    notices: Vec<(usize, ContextBlock)>,
}

impl CatalogWindow {
    /// Start with a full current catalog and no updates.
    pub(super) fn new(
        route: (String, ModelId, CodemodeSelection),
        (head, blocks): (AgentHead, usize),
        baseline: Baseline,
        hosted: Vec<tau_proto::HostedToolDefinition>,
        incremental: bool,
        tools: &[ToolDefinition],
        exec: ExecCatalog,
    ) -> Self {
        Self {
            route,
            head,
            blocks,
            baseline,
            hosted,
            incremental,
            declarations: tools.to_vec(),
            direct: visible(tools),
            exec,
            notices: Vec::new(),
        }
    }

    /// Append new diffs after complete call/result rounds and restore earlier
    /// notices at their original positions to keep represented history stable.
    pub(super) fn project(
        &mut self,
        head: AgentHead,
        context: &mut PromptContext,
        tools: &mut Vec<ToolDefinition>,
        exec: ExecCatalog,
    ) {
        let direct = visible(tools);
        let mut updates = Vec::new();
        for name in self
            .direct
            .keys()
            .filter(|name| !direct.contains_key(*name))
        {
            updates.push(format!("Direct tool `{name}` is no longer available."));
        }
        for (name, tool) in &direct {
            if self.direct.get(name) == Some(tool) {
                continue;
            }
            if self.incremental {
                updates.push(format!(
                    "Direct tool `{name}` is available. Use its latest declaration."
                ));
            } else {
                // Never expose the backing name, even in a replacement schema.
                let mut public = tool.clone();
                public.name = ToolName::new(name);
                public.model_visible_name = None;
                updates.push(format!(
                    "New or updated direct tool (provider support may lag): {}",
                    serde_json::to_string(&public).expect("JSON tool definition")
                ));
            }
        }
        let old = self.exec.deferred();
        let new = exec.deferred();
        let mut changed = BTreeSet::new();
        if self.exec.discovery != exec.discovery {
            if let Some(line) = &exec.discovery {
                updates.push(format!("Use discovery in exec (bind again): {line}"));
            } else {
                updates.push("Discovery unavailable; do not use `tool` for lookup.".into());
            }
        }
        if (self.exec.media != exec.media || self.exec.discovery != exec.discovery)
            && (!self.exec.media.is_empty() || !exec.media.is_empty())
        {
            if exec.discovery.is_some() && !exec.media.is_empty() {
                changed.insert("media");
            } else if exec.media.is_empty() {
                updates.push("Media helpers no longer available.".into());
            } else {
                updates.push(format!("Current media helpers: {}", exec.media));
            }
        }
        for (name, entry) in &self.exec.aliases {
            if Some(entry) == exec.aliases.get(name)
                && old.get(name.as_str()) == new.get(name.as_str())
            {
                continue;
            }
            if let Some(group) = old.get(name.as_str()) {
                if exec.discovery.is_some() {
                    changed.insert(*group);
                }
            } else if !exec.aliases.contains_key(name)
                && !(name == super::discovery_tool::NAME && exec.discovery.is_some())
            {
                updates.push(format!("`{name}` is no longer available in exec."));
            }
        }
        let shell_guidance = exec.shell_guidance_alias();
        for (name, entry) in &exec.aliases {
            let lost_details = self.exec.discovery.is_some()
                && exec.discovery.is_none()
                && self.exec.display_signature(entry, false)
                    != exec.display_signature(entry, false);
            if self.exec.aliases.get(name) != Some(entry)
                || old.get(name.as_str()) != new.get(name.as_str())
                || lost_details
            {
                if let Some(group) = new.get(name.as_str()) {
                    changed.insert(*group);
                } else {
                    let signature = exec.display_signature(entry, shell_guidance == Some(name));
                    updates.push(format!("New or updated in exec (bind again): {signature}"));
                }
            }
        }
        for group in changed {
            updates.push(
                if new.values().any(|g| *g == group) || (group == "media" && !exec.media.is_empty())
                {
                    format!(
                        "Exec family {group} changed; query discovery for {group} and bind again."
                    )
                } else {
                    format!("Exec family {group} no longer available.")
                },
            );
        }
        self.head = head;
        self.direct = direct;
        self.exec = exec;
        if !self.incremental {
            tools.clone_from(&self.declarations);
        }
        if !updates.is_empty() {
            // This is a derived comparison, not a journal occurrence with
            // an admission clock. Dispatch time would destabilize repeated
            // projections.
            let text = SemanticEnvelope::ToolAvailability.render(&updates.join("\n"));
            let message = ContextItem::Message(MessageItem {
                role: ContextRole::System,
                content: vec![tau_proto::ContentPart::Text { text }],
                phase: None,
                provider_content: Vec::new(),
                responses_raw_json: None,
            });
            // Keep a newly submitted task last; never interleave a call and
            // its result or insert into an already represented prefix.
            let before_task = context.blocks.len() > self.blocks
                && matches!(context.blocks.last(), Some(ContextBlock::UserInput(_)));
            self.notices.push((
                context.blocks.len() - usize::from(before_task),
                ContextBlock::UserInput(tau_proto::UserInputBlock {
                    items: vec![message],
                }),
            ));
        }
        self.blocks = context.blocks.len();
        for (offset, (index, block)) in self.notices.iter().enumerate() {
            context
                .blocks
                .insert((*index + offset).min(context.blocks.len()), block.clone());
        }
    }
}

fn visible(tools: &[ToolDefinition]) -> BTreeMap<String, ToolDefinition> {
    tools
        .iter()
        .map(|tool| {
            (
                tool.model_visible_name
                    .as_ref()
                    .unwrap_or(&tool.name)
                    .to_string(),
                tool.clone(),
            )
        })
        .collect()
}
