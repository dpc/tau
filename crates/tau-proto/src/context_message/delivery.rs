use super::*;

impl ContextMessage {
    /// Adapt producer content to the existing external delivered-report schema.
    ///
    /// The publisher and target remain surrounding report claims; only the
    /// harness's authenticated publication path establishes their authority.
    /// An external report requires a participant. Custom `connection_id` is
    /// ordinary presentation metadata, not the legacy compact-handle policy.
    pub fn into_delivered<Publisher>(
        self,
        publisher: Publisher,
        target: crate::MessageAgentTarget,
        message_id: crate::MessageFactId,
    ) -> Result<crate::MessageDelivered<Publisher>, String> {
        let metadata = self.metadata.unwrap_or_default();
        let sender = metadata
            .sender
            .ok_or("external messages require a sender")?;
        let mut report = crate::MessageDelivered::new(
            publisher,
            target,
            message_id,
            sender,
            metadata.conversation,
            self.body,
        );
        report.links = (metadata.links != MessageLinks::default()).then_some(metadata.links);
        report.source_locator = metadata.source_locator;
        report.reply_context = metadata.reply_context;
        report.mention_evidence = metadata.mentions;
        report.attributes = metadata.attributes;
        Ok(report)
    }
}
