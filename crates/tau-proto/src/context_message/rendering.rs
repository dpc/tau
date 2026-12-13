use super::*;

impl ContextMessage {
    /// Render participant metadata and body without claiming source authority.
    ///
    /// The delivery owner must still supply the outer authenticated source
    /// frame. Native relationships and quotes never supply reply capabilities.
    #[must_use]
    pub fn render(&self) -> String {
        self.render_at(crate::UnixMicros::default())
    }

    /// Render descriptive content using the owning delivery's admission clock.
    #[must_use]
    pub fn render_at(&self, time: crate::UnixMicros) -> String {
        let metadata = self.metadata();
        let mut attributes = Vec::new();
        for (name, id) in [
            ("root_id", metadata.links.root_id.as_ref()),
            ("previous_id", metadata.links.previous_id.as_ref()),
            ("reply_to_id", metadata.links.reply_to_id.as_ref()),
        ] {
            if let Some(id) = id {
                attributes.push((name, id.as_str().to_owned()));
            }
        }
        if let Some(sender) = &metadata.sender {
            if !sender.stable_id.is_empty() {
                attributes.push(("sender_ref", sender.stable_id.clone()));
            }
            if let Some(display) = &sender.display_name {
                attributes.push(("sender_display", display.clone()));
            }
            if let Some(auth) = sender.sender_auth {
                attributes.push(("sender_auth", auth.as_str().to_owned()));
            }
            if let Some(trust) = sender.sender_trust {
                attributes.push(("sender_trust", trust.as_str().to_owned()));
            }
        }
        if let Some(conversation) = &metadata.conversation {
            attributes.push((
                "conversation",
                conversation
                    .alias
                    .as_ref()
                    .or(conversation.display_name.as_ref())
                    .unwrap_or(&conversation.stable_id)
                    .clone(),
            ));
        }
        if let Some(source) = &metadata.source_locator {
            attributes.push(("source", source.message_address()));
        }
        if let Some(mentions) = metadata
            .mentions
            .as_ref()
            .and_then(|mentions| mentions.projection(&self.body, true))
        {
            attributes.push(("mentions", mentions));
        }
        let reply = metadata
            .reply_context
            .as_ref()
            .filter(|reply| reply.valid());
        if let Some(reply) = reply {
            attributes.push((
                "reply_relation",
                match reply.relation {
                    crate::MessageReplyRelation::Reply => "reply",
                    crate::MessageReplyRelation::ThreadRoot => "thread_root",
                }
                .to_owned(),
            ));
            match &reply.reference {
                Some(crate::MessageReplyReference::Canonical(reference)) => {
                    attributes.push((
                        "reply_to_publisher",
                        reference.publisher_extension_id.as_str().to_owned(),
                    ));
                    attributes.push(("reply_to", reference.message_id.as_str().to_owned()));
                }
                Some(crate::MessageReplyReference::Descriptive(reference)) => {
                    attributes.push(("reply_to", reference.clone()));
                }
                None => {}
            }
        }
        let attributes = attributes
            .into_iter()
            .map(|(name, value)| (name, crate::visible_escape_metadata(&value)))
            .collect::<Vec<_>>();
        let output = crate::MESSAGE_PAYLOAD_ENVELOPE
            .render_attributed_with_custom(&attributes, &metadata.attributes, &self.body)
            .expect("shared message fields follow the registered order");
        let mut output = crate::MESSAGE_PAYLOAD_ENVELOPE.with_time(output, time);
        if let Some(quote) =
            reply.and_then(|reply| crate::message_fact::render_quoted_message_at(reply, time))
        {
            output.push('\n');
            output.push_str(&quote);
        }
        output
    }

    /// Preserve a delivery's established outer family and authenticated fields.
    ///
    /// Body-only messages retain their historical framing. Rich content uses a
    /// nested semantic message, keeping participant metadata apart from
    /// identity supplied by the delivery owner.
    #[must_use]
    pub fn render_in(
        &self,
        envelope: crate::SemanticEnvelope,
        source: &[(&str, String)],
    ) -> String {
        self.render_in_at(envelope, source, crate::UnixMicros::default())
    }

    /// Render both the source frame and rich content at one admission time.
    #[must_use]
    pub fn render_in_at(
        &self,
        envelope: crate::SemanticEnvelope,
        source: &[(&str, String)],
        time: crate::UnixMicros,
    ) -> String {
        if self.is_plain_text() {
            envelope.render_fields_at(time, source, &self.body)
        } else {
            envelope.render_fields_at(time, source, &self.render_at(time))
        }
    }
}
