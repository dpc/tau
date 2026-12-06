use std::time::Duration;

use tau_proto::{
    AgentId, CapturedTurn, ContextMessage, Event, ExtInternalPromptSubmitRequest,
    InternalPromptContent, ProtocolVersion,
};

use crate::{ClientError, ClientHandle, ClientResult};

impl ClientHandle {
    /// Enqueue one captured conversational turn with one correlation and
    /// delivery decision. Pass `Configure.harness_protocol_version` from the
    /// live connection. Older or unknown hosts receive only `unsplit`. Success
    /// means local enqueue, not durable delivery; never send another fallback
    /// after an uncertain outcome.
    pub fn submit_captured_turn_detached(
        &self,
        version: Option<ProtocolVersion>,
        agent_id: AgentId,
        ctx_id: Option<String>,
        delivery_delay: Option<Duration>,
        unsplit: ContextMessage,
        parts: Vec<ContextMessage>,
    ) -> ClientResult<()> {
        let content = if version.is_some_and(|v| v.major == 29 && v.minor >= 9) {
            InternalPromptContent::CapturedTurn(
                CapturedTurn::new(unsplit, parts).map_err(ClientError::handler)?,
            )
        } else {
            InternalPromptContent::Data(unsplit)
        };
        self.emit_transient_detached(Event::ExtInternalPromptSubmitRequest(
            ExtInternalPromptSubmitRequest {
                agent_id,
                ctx_id,
                delivery_delay,
                content,
                activation_kind: None,
            },
        ))
    }
}

#[cfg(test)]
mod tests;
