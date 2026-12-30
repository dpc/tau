//! Source SDK adapter for extensions that ship their own Markdown guides.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use tau_proto::skill_catalog::{
    CatalogTarget, SkillCatalog, SkillRead, SkillReadError, SkillReadReply,
};
use tau_proto::{
    ExtensionSessionDiscoverySnapshotDeclared, HarnessInputMessage, HarnessOutputMessage,
    SessionStarted,
};

use crate::{ClientResult, EventContext, ExtensionBuilder};

impl<State: 'static> ExtensionBuilder<State> {
    /// Publish a session-scoped inventory and serve live reads from its owner.
    /// `capture` must use only the package's explicit guide paths and return a
    /// fresh registry. An absent/old harness gets an empty snapshot and normal
    /// readiness, never path-only skills. Live and replay deliveries for the
    /// same session on this connection share one publication. Register this
    /// once per producer.
    pub fn packaged_guides<Owner: 'static>(
        &mut self,
        capture: impl Fn(&mut State, CatalogTarget) -> ClientResult<Owner> + 'static,
        declaration: impl Fn(&Owner) -> &SkillCatalog + 'static,
        read: impl Fn(&Owner, SkillRead) -> SkillReadReply + 'static,
    ) -> &mut Self {
        let supported = Rc::new(Cell::new(false));
        let configured = Rc::clone(&supported);
        let staged = Rc::new(RefCell::new(None));
        let publication = Rc::clone(&staged);
        let mut owner = None;
        let published_session = RefCell::new(None);
        let publish = Rc::new(move |cx: EventContext<'_, State, SessionStarted>| {
            let session = cx.event.session_id.clone();
            // Catch-up can replay SessionStarted while acceptance is pending
            // or while agents still hold addresses in the accepted catalog.
            if published_session.borrow().as_ref() == Some(&session) {
                return Ok(());
            }
            let target = CatalogTarget::Session {
                session_id: session.clone(),
            };
            let next = if supported.get() {
                match capture(cx.state, target) {
                    Ok(owner) => Some(owner),
                    Err(error) => {
                        cx.handle.request_notice(
                            format!("packaged guide discovery failed: {error}"),
                            tau_proto::NoticeLevel::Warning,
                        )?;
                        None
                    }
                }
            } else {
                None
            };
            let catalog = next
                .as_ref()
                .map(|registry| Box::new(declaration(registry).clone()));
            let catalog_id = catalog.as_ref().map(|catalog| catalog.id);
            cx.handle.declare_session_discovery_snapshot(
                ExtensionSessionDiscoverySnapshotDeclared {
                    catalog,
                    session_id: session.clone(),
                    skills: vec![],
                    agents_files: vec![],
                    frontmatter_diagnostics: vec![],
                },
            )?;
            publication.replace(next.zip(catalog_id));
            cx.handle.emit_session_context_ready(session.clone())?;
            published_session.replace(Some(session));
            Ok(())
        });
        let restore = Rc::clone(&publish);
        self.register_session_context_provider()
            .configure_raw(move |cx| {
                configured.set(tau_proto::skill_catalog::supported_by(
                    cx.configure.harness_protocol_version,
                ));
                if !configured.get() {
                    cx.handle.request_notice(
                        "packaged skills require a protocol 29.1 harness",
                        tau_proto::NoticeLevel::Warning,
                    )?;
                }
                Ok(())
            })
            .on_live::<SessionStarted>(move |cx| publish(cx))
            .on_restore::<SessionStarted>(move |cx| restore(cx))
            .on_output_message(move |message, _, handle| {
                if let HarnessOutputMessage::SkillCatalogAccepted(id) = message {
                    let mut staged = staged.borrow_mut();
                    if staged.as_ref().is_some_and(|(_, pending)| id == pending) {
                        owner = staged.take().map(|(owner, _)| owner);
                    }
                }
                if let HarnessOutputMessage::SkillRead(request) = message {
                    let reply = owner.as_ref().map_or(
                        SkillReadReply {
                            request: *request,
                            outcome: Err(SkillReadError::UnknownCatalog),
                        },
                        |registry| read(registry, *request),
                    );
                    handle.send(HarnessInputMessage::SkillReadReply(Box::new(reply)))?;
                }
                Ok(())
            })
    }
}
