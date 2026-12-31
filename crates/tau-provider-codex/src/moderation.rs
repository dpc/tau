//! Closed diagnostic evidence from Codex's moderation metadata side channel.

use serde_json::Value;

/// An allowlisted stage and detector that reported a block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ModerationBlock {
    /// Prompt-stage OmniMod detector.
    PromptOmnimod,
    /// Tool-call-stage hascot v11 detector.
    ToolCallHascotV11,
}

impl ModerationBlock {
    /// Return the fixed display label for this stage and detector.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::PromptOmnimod => "request_blocked: prompt.omnimod",
            Self::ToolCallHascotV11 => "request_blocked: tool_call.hascot_v11",
        }
    }
}

/// One bounded, response-local observation, never a policy decision.
pub(crate) struct ModerationObservation {
    /// Response ID used only for equality, never displayed or replayed.
    response_id: String,
    /// Closed stage/detector pair, or sticky ambiguity after conflicting facts.
    block: Option<ModerationBlock>,
}

impl ModerationObservation {
    /// Accumulate agreement without assuming the events replace earlier facts.
    pub(crate) fn observe(slot: &mut Option<Self>, event: &Value) {
        let Some(new) = Self::from_metadata(event) else {
            return;
        };
        if let Some(previous) = slot {
            if new.response_id != previous.response_id || new.block != previous.block {
                previous.block = None;
            }
        } else {
            *slot = Some(new);
        }
    }

    /// Read only allowlisted detector slots and their boolean block facts.
    fn from_metadata(event: &Value) -> Option<Self> {
        let response_id = event["response_id"].as_str()?;
        if response_id.is_empty() || response_id.len() > 256 {
            return None;
        }
        let metadata = &event["metadata"]["openai_chatgpt_moderation_metadata"];
        let blocked = |stage: &str, detector: &str| {
            metadata[stage][detector]["outputs"]
                .as_array()
                .is_some_and(|outputs| {
                    outputs
                        .iter()
                        .any(|output| output["is_blocked"].as_bool() == Some(true))
                })
        };
        let block = match (
            blocked("prompt", "omnimod"),
            blocked("tool_call", "hascot_v11"),
        ) {
            (true, false) => Some(ModerationBlock::PromptOmnimod),
            (false, true) => Some(ModerationBlock::ToolCallHascotV11),
            // Do not pick a cause when both known detectors reported a block.
            (true, true) => None,
            (false, false) => return None,
        };
        Some(Self {
            response_id: response_id.to_owned(),
            block,
        })
    }

    /// Return the closed fact only for a terminal event for the same response.
    pub(crate) fn for_terminal(&self, event: &Value) -> Option<ModerationBlock> {
        let response_id = match event["type"].as_str()? {
            "error" => event["response_id"].as_str(),
            "response.failed" => event["response"]["id"].as_str(),
            _ => None,
        };
        if response_id == Some(self.response_id.as_str()) {
            self.block
        } else {
            None
        }
    }
}
