use std::collections::HashSet;

/// Reconstructed visibility within one selected provider-context window.
///
/// Replacement bytes remain opaque: only selected transcript suffix entries
/// consume scopes, so compaction rearms notices without durable tracking.
#[derive(Default)]
pub(super) struct IncomingNotices<'a> {
    /// Local incoming configuration scopes already rendered in this window.
    seen: HashSet<Scope<'a>>,
}

/// Identity of a local guidance configuration, never a remote claimed sender.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum Scope<'a> {
    /// The receiving session's single global incoming-notice setting.
    InterSession,
    /// Rooms on the same bridge can share a set of affordances. An offer
    /// with a different key set gets its own first-contact hint.
    MessageOptions(&'a str, &'a [String]),
    /// A stable endpoint identity namespaced by the authenticated publisher.
    Endpoint(&'a tau_proto::MessagePublisherId, &'a str),
}

impl<'a> IncomingNotices<'a> {
    /// Present only the first authorized snapshot in this selected window.
    pub(super) fn message_options(
        &mut self,
        snapshot: &'a (tau_proto::channel_route::RouteLocator, Vec<String>),
        time: tau_proto::UnixMicros,
    ) -> Option<String> {
        let (source, names) = snapshot;
        if names.is_empty()
            || !self
                .seen
                .insert(Scope::MessageOptions(source.instance(), names))
        {
            return None;
        }
        let body = format!(
            "{} message options: {}",
            source.message_address(),
            names.join(", ")
        );
        let notice = tau_proto::NOTICE_PAYLOAD_ENVELOPE
            .render_attributed(&[("origin", "harness".to_owned())], &body)
            .expect("registered notice origin");
        Some(tau_proto::NOTICE_PAYLOAD_ENVELOPE.with_time(notice, time))
    }

    /// Select complete producer content while retaining body-based suppression.
    pub(super) fn select_notice(
        &mut self,
        scope: Scope<'a>,
        notice: Option<&'a tau_proto::ContextNotice>,
    ) -> Option<&'a tau_proto::ContextNotice> {
        notice.filter(|notice| !notice.body().is_empty() && self.seen.insert(scope))
    }

    /// Select the first nonempty snapshot for a scope in this context.
    pub(super) fn select(&mut self, scope: Scope<'a>, text: Option<&'a str>) -> Option<&'a str> {
        text.filter(|text| !text.is_empty() && self.seen.insert(scope))
    }
}
