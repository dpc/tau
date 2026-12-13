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

impl ContextMessage {
    /// Copy participant content for a local handoff, without transporting the
    /// bridge's private extension data, acceptance binding or delivery advice.
    pub fn routed_delivery(fact: &crate::MessageDelivered) -> Option<Self> {
        let source = fact.source_locator.clone()?;
        let mut sender = fact.sender.clone();
        let mut attributes = fact.attributes.clone();
        if let Some(connection) = fact.connection_id.filter(|_| fact.presentation.is_none()) {
            attributes
                .insert("connection_id", connection.to_string())
                .ok()?;
        }
        if fact.presentation.is_some() || fact.connection_id.is_some() {
            sender.stable_id.clear();
        }
        if fact.presentation.is_some() {
            sender.display_name = None;
        }
        Some(Self {
            body: fact.text.clone(),
            metadata: Some(Box::new(MessageMetadata {
                source_locator: Some(source),
                sender: Some(sender),
                conversation: fact.conversation.clone(),
                links: fact.links.clone().unwrap_or_default(),
                reply_context: fact.reply_context.clone(),
                mentions: fact.mention_evidence.clone(),
                attributes,
            })),
        })
    }

    /// Exact native address carried by participant content, not a grant.
    pub fn route_locator(&self) -> Option<&crate::channel_route::RouteLocator> {
        self.metadata().source_locator.as_ref()
    }
}
