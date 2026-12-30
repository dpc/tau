//! Destination-aware projection under `REQ-best-effort-provider-switching`.

use tau_proto::{ContextItem, ProviderName};

/// Replay decisions that remain relevant until directed delivery.
#[derive(Clone, Default)]
pub(crate) struct ProviderReplay {
    /// Whether incompatible provider material was stripped.
    pub(crate) omitted: bool,
    /// Exact cross-account routes needed by retained private material.
    pub(crate) used_compatible_sources: std::collections::HashSet<tau_proto::ModelId>,
}

/// Request-local conversion state; canonical transcript items remain untouched.
pub(super) struct ProviderContextProjection<'a> {
    /// Configured destination provider, independent of the model name.
    pub(super) destination: &'a ProviderName,
    /// Exact account aliases resolved from trusted frozen private route
    /// settings.
    pub(super) additional_compatible_sources: &'a std::collections::HashSet<tau_proto::ModelId>,
    /// Decisions carried forward to delivery.
    pub(super) replay: ProviderReplay,
    /// Whether conversion would discard an opaque history replacement.
    pub(super) incompatible_compaction: bool,
}

impl ProviderContextProjection<'_> {
    /// Removes only provider-owned material lacking known compatible origin.
    pub(super) fn project(
        &mut self,
        tree: &tau_core::AgentTree,
        node: Option<tau_core::NodeId>,
        block: &mut tau_proto::ContextBlock,
        replaces_history: bool,
    ) {
        let source = node.and_then(|node| tree.provider_model_for_node(node));
        if source.is_some_and(|model| &model.provider == self.destination) {
            return;
        }
        let alias = source.filter(|model| self.additional_compatible_sources.contains(model));
        let strip = alias.is_none();
        let mut private = false;
        let items = match block {
            tau_proto::ContextBlock::UserInput(input) => &mut input.items,
            tau_proto::ContextBlock::AssistantResponse(response) => {
                private |= response.provider_response_id.is_some();
                if strip {
                    response.provider_response_id = None;
                }
                &mut response.output_items
            }
            tau_proto::ContextBlock::ToolResults(_) => return,
        };
        let had_items = !items.is_empty();
        // Classify once: a route is a dependency exactly when losing it
        // would change this block or invalidate a replacement window.
        items.retain_mut(|item| match item {
            ContextItem::Reasoning(_)
            | ContextItem::ReasoningText(_)
            | ContextItem::UnknownProviderItem(_) => {
                private = true;
                !strip
            }
            ContextItem::Compaction(_) => {
                self.incompatible_compaction |= strip && replaces_history;
                private = true;
                !strip
            }
            ContextItem::Message(message) => {
                private |= message.responses_raw_json.is_some();
                if strip {
                    message.responses_raw_json = None;
                }
                true
            }
            ContextItem::ToolCall(call) => {
                private |= call.responses_envelope.is_some();
                if strip {
                    call.responses_envelope = None;
                }
                true
            }
            ContextItem::ToolResult(_)
            | ContextItem::LocalCompactionNarrative(_)
            | ContextItem::CompactionTrigger => true,
        });
        // Even without a Compaction item, these items can be the only
        // remaining representation of the compacted prefix.
        self.incompatible_compaction |= strip && replaces_history && had_items && items.is_empty();
        if private {
            if let Some(source) = alias {
                self.replay.used_compatible_sources.insert(source.clone());
            } else {
                self.replay.omitted = true;
            }
        }
    }
}
