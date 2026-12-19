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
        self.submit_captured_turn_with_audio_detached(
            version,
            agent_id,
            ctx_id,
            delivery_delay,
            unsplit,
            parts,
            None,
        )
    }

    /// As `submit_captured_turn_detached`, optionally forwarding one recording
    /// with the whole transcript on 29.60+. Use the original upload descriptor.
    /// Compatible providers may also receive it on later history replay.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_captured_turn_with_audio_detached(
        &self,
        version: Option<ProtocolVersion>,
        agent_id: AgentId,
        ctx_id: Option<String>,
        delivery_delay: Option<Duration>,
        unsplit: ContextMessage,
        parts: Vec<ContextMessage>,
        audio: Option<tau_proto::AudioReference>,
    ) -> ClientResult<()> {
        let content = if version.is_some_and(ProtocolVersion::supports_captured_turns) {
            InternalPromptContent::CapturedTurn(
                CapturedTurn::new(unsplit, parts).map_err(ClientError::handler)?,
            )
        } else {
            InternalPromptContent::Data(unsplit)
        };
        self.submit_transcript(version, agent_id, ctx_id, delivery_delay, content, audio)
    }

    /// Enqueue ordinary Data once, attaching audio under the same rules as
    /// `submit_captured_turn_with_audio_detached`. Use the live Configure
    /// version. Success is local enqueue only; do not retry an uncertain
    /// outcome.
    pub fn submit_data_with_audio_detached(
        &self,
        version: Option<ProtocolVersion>,
        agent_id: AgentId,
        ctx_id: Option<String>,
        delivery_delay: Option<Duration>,
        message: ContextMessage,
        audio: Option<tau_proto::AudioReference>,
    ) -> ClientResult<()> {
        self.submit_transcript(
            version,
            agent_id,
            ctx_id,
            delivery_delay,
            InternalPromptContent::Data(message),
            audio,
        )
    }

    fn submit_transcript(
        &self,
        version: Option<ProtocolVersion>,
        agent_id: AgentId,
        ctx_id: Option<String>,
        delivery_delay: Option<Duration>,
        content: InternalPromptContent,
        audio: Option<tau_proto::AudioReference>,
    ) -> ClientResult<()> {
        let content = match audio {
            Some(audio) if version.is_some_and(ProtocolVersion::supports_prompt_audio) => {
                content.with_audio(audio).map_err(ClientError::handler)?
            }
            _ => content,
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
