//! Publish each local note independently after policy commits.
use std::sync::{Arc, Mutex};

use super::transition::{Action, Note};
use super::*;
use crate::harness::subagents_tool;

type Call = (ToolCallId, ToolName, tau_proto::ToolType);

/// One tool settlement shared by the independently intercepted receipts.
struct Batch {
    /// Main whose call should observe the receipts.
    owner: AgentId,
    /// Original live tool, never executed again.
    call: Call,
    /// Successful policy result including any native selectors.
    result: CborValue,
    /// Original control operation, retained through worker delivery.
    display: ControlDisplay,
    /// Per-worker outcomes, only surfaced on partial failure.
    outcomes: Mutex<Vec<NoteOutcome>>,
}

struct NoteOutcome {
    /// Whether this notice or copy failed.
    failed: bool,
    /// Detailed report for the model on partial failure.
    summary: String,
    /// The occurrence this note attempted to copy, if any.
    copy: Option<u64>,
}

pub(crate) struct NoticeCompletion {
    /// Exact transition, retained even when the assignment is gone.
    note: Note,
    /// The last completion settles the tool.
    batch: Arc<Batch>,
}

impl NoticeCompletion {
    /// Check the original worker creation again after interception.
    pub(in crate::harness) fn recipient_is_current(&self, h: &Harness) -> bool {
        let a = &self.note.route.assignment;
        if self.note.action == Action::Forward
            && (h.main_agent_id() != Some(&a.issuer.agent)
                || !h
                    .peer_member(&a.issuer.agent)
                    .is_some_and(|(m, _)| m == a.issuer)
                || !h.copy_source_is_current(a)
                || !h.forwardings().any(|f| f.assignment == *a && !f.denied))
        {
            return false;
        }
        let target = &a.target;
        h.peer_member(&target.agent)
            .is_some_and(|(m, _)| &m == target)
    }
}

impl Harness {
    /// Compute the worker-facing delta of a single committed route mutation.
    pub(in crate::harness) fn notify_route_change(
        &mut self,
        old: Option<Forwarding>,
        new: Option<Forwarding>,
        live: bool,
        call: Call,
        display: ControlDisplay,
    ) {
        let display = match new.as_ref().or(old.as_ref()) {
            Some(route) => display.with_route(route),
            None => display,
        };
        if let Some(route) = &new
            && route.counts_ingress()
        {
            self.start_route_counter(route.assignment.generation);
        }
        let result = new.as_ref().map_or_else(
            || CborValue::Text("cleared".into()),
            |f| tau_proto::json_to_cbor(&f.row()),
        );
        let changed = old
            .as_ref()
            .zip(new.as_ref())
            .is_some_and(|(a, b)| a.assignment.target == b.assignment.target);
        let mut notes = Vec::new();
        if !changed && let Some(route) = old {
            notes.push(Note::removed(route, live));
        }
        if let Some(route) = new {
            notes.push(Note {
                route,
                action: if changed {
                    Action::Changed
                } else {
                    Action::Added
                },
                live,
            });
        }
        if let Some(n) = notes
            .last()
            .filter(|n| n.action != Action::Removed && n.route.assignment.current.is_some())
        {
            notes.push(Note {
                action: Action::Forward,
                ..n.clone()
            });
        }
        self.publish_route_notes(notes, call, result, display);
    }

    /// A single revoke can remove several exact peer lanes.
    pub(in crate::harness) fn notify_revoked_routes(
        &mut self,
        old: Vec<Forwarding>,
        call: Call,
        result: CborValue,
        display: ControlDisplay,
    ) {
        self.publish_route_notes(
            old.into_iter().map(|f| Note::removed(f, false)).collect(),
            call,
            result,
            display,
        );
    }

    pub(super) fn publish_route_notes(
        &mut self,
        notes: Vec<Note>,
        call: Call,
        result: CborValue,
        display: ControlDisplay,
    ) {
        // An inbound deny has no worker to notify.
        let owner = notes[0].route.assignment.issuer.agent.clone();
        let notes = notes
            .into_iter()
            .filter(|n| n.route.assignment.target.agent != owner)
            .collect::<Vec<_>>();
        if notes.is_empty() {
            self.finish_harness_owned_tool_with_cbor_result(
                &owner,
                call.0,
                call.1,
                call.2,
                result,
                Some(display.finished(None, None)),
            );
            return;
        }
        let batch = Arc::new(Batch {
            owner,
            call,
            result,
            display,
            outcomes: Mutex::default(),
        });
        for note in notes {
            self.publish_route_note(NoticeCompletion {
                note,
                batch: batch.clone(),
            });
        }
        // A synchronous completion may have released all other references.
        self.settle_route_notes(batch);
    }

    fn publish_route_note(&mut self, n: NoticeCompletion) {
        let id = n.note.id();
        let a = &n.note.route.assignment;
        if !n.recipient_is_current(self) {
            let reason = if n.note.action == Action::Forward {
                "original worker, rule or source unavailable"
            } else {
                "original worker unavailable"
            };
            self.finish_route_notice(n, Some(reason));
            return;
        }
        if n.note.action == Action::Forward {
            let received = match self.current_copy(&n.note.route) {
                Ok(m) => m,
                Err(e) => return self.finish_route_notice(n, Some(e)),
            };
            if self
                .session_runtime
                .agent_store
                .agent(a.target.agent.as_str())
                .is_some_and(|t| t.has_inbound_message(&received.message_id))
            {
                return self.finish_route_notice(n, None);
            }
            return self.publish_route_receive(n, received);
        }
        if self
            .session_runtime
            .agent_store
            .agent(a.target.agent.as_str())
            .is_some_and(|t| t.has_route_notice(id))
        {
            self.finish_route_notice(n, None);
            return;
        }
        let kind = tau_proto::AgentMessageKind::RouteAssignment(id);
        let pending = &self.peer_messaging.pending_external_receive_acks;
        if pending.len() >= subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS
            || pending.values().any(|p| p.expected_receive.kind == kind)
        {
            self.finish_route_notice(n, Some("worker receipt queue busy"));
            return;
        }
        let source = n.note.route.notice_source();
        let action = match n.note.action {
            Action::Removed if n.note.route.denied => {
                format!("I removed your sending denial for {source}; this is not a grant")
            }
            _ if n.note.route.denied => {
                format!("I denied you permission to send to {source}. Do not retry")
            }
            Action::Forward => unreachable!("handled above"),
            Action::Added => format!("I assigned {source} to you"),
            Action::Changed => format!("I changed your assignment for {source}"),
            Action::Removed => format!("I removed your assignment for {source}"),
        };
        let body = format!(
            "{action} (generation {}). Purpose: {}",
            a.generation,
            a.purpose
                .as_ref()
                .map_or("not recorded", RoutePurpose::as_str)
        );
        let received = tau_proto::AgentMessageReceived {
            kind,
            message: body.into(),
            sender_id: a.issuer.agent.clone(),
            recipient_id: a.target.agent.clone(),
            message_id: subagents_tool::next_agent_message_id(&a.issuer.agent),
            delivery_delay: None,
            sender_session_id: None,
            cli_origin: None,
            watch_provider_status: None,
            watch_work_status: None,
            watch_long_wait: None,
            watch_lifecycle: None,
            sender_notice: None,
            recipient_notice: None,
            peer_address: None,
            intended_recipient: None,
            route_request: None,
            peer_review: None,
        };
        self.publish_route_receive(n, received);
    }

    fn publish_route_receive(
        &mut self,
        n: NoticeCompletion,
        received: tau_proto::AgentMessageReceived,
    ) {
        self.publish_worker_receive(received, WorkerReceive::Notice(Box::new(n)));
    }

    /// All route deliveries share the same bounded admission and commit cut.
    pub(super) fn publish_worker_receive(
        &mut self,
        received: tau_proto::AgentMessageReceived,
        completion: WorkerReceive,
    ) {
        let target = &received.recipient_id;
        let pending = &self.peer_messaging.pending_external_receive_acks;
        if pending.len() >= subagents_tool::MAX_INBOUND_PEER_AUTH_JOBS
            || pending.contains_key(&received.message_id)
        {
            return completion.finish(self, Some("worker receipt queue busy"));
        }
        let rate_admitted_at = match self.admit_peer_input(
            target,
            subagents_tool::external_agent_message_admission_bytes(&received),
        ) {
            Ok(t) => t,
            Err(e) => {
                completion.finish(self, Some(&e));
                return;
            }
        };
        self.peer_messaging.pending_external_receive_acks.insert(
            received.message_id.clone(),
            PendingExternalReceiveAck {
                session_generation: self.session_runtime.current_session_generation,
                recipient_id: target.clone(),
                recipient: tau_proto::ExternalAgentMessageRecipient::Exact(target.clone()),
                expected_receive: received.clone(),
                canceled: false,
                started: false,
                rate_admitted_at,
                completion: PendingPeerReceiveCompletion::RouteWorker(completion),
            },
        );
        self.publish_agent_receive_at(received, Instant::now());
    }

    /// Settle the route tool without repeating or rolling back its effect.
    pub(in crate::harness) fn finish_route_notice(
        &mut self,
        n: NoticeCompletion,
        error: Option<&str>,
    ) {
        let id = n.note.id();
        let worker = &n.note.route.assignment.target.agent;
        let outcome = match error {
            None if n.note.action == Action::Forward => format!("@{worker}: forwarded"),
            Some(reason) if n.note.action == Action::Forward => format!(
                "@{worker}: assigned, not forwarded ({reason}). Retry route forward with current {} and generation {id}.",
                n.note.route.assignment.current.expect("copy occurrence")
            ),
            None => format!("@{worker}: delivered"),
            Some(reason) => format!(
                "@{worker}: notice pending ({reason}). Retry route notify with generation {id}."
            ),
        };
        n.batch
            .outcomes
            .lock()
            .expect("notice outcomes")
            .push(NoteOutcome {
                failed: error.is_some(),
                summary: outcome,
                copy: if n.note.action == Action::Forward {
                    n.note.route.assignment.current
                } else {
                    None
                },
            });
        if n.note.live && n.note.action != Action::Forward {
            let pending = &mut self.extensions.channel_routes.failed_live_notes;
            pending.retain(|p| p.id() != id);
            if error.is_some() {
                if pending.len() >= 256 {
                    pending.pop_front();
                }
                pending.push_back(n.note);
            }
        }
        self.settle_route_notes(n.batch);
    }

    fn settle_route_notes(&mut self, batch: Arc<Batch>) {
        let Some(batch) = Arc::into_inner(batch) else {
            return;
        };
        let (call, name, ty) = batch.call;
        if self.live_route_control_owner(&call) != Some(&batch.owner) {
            return;
        }
        let outcomes = batch.outcomes.into_inner().expect("notice outcomes");
        let copied = outcomes.iter().filter(|o| !o.failed).find_map(|o| o.copy);
        if outcomes.iter().any(|o| o.failed) {
            let label = if outcomes.iter().any(|o| o.failed && o.copy.is_some()) {
                "assigned, not forwarded"
            } else {
                "committed, notice pending"
            };
            let summary = outcomes
                .into_iter()
                .map(|o| o.summary)
                .collect::<Vec<_>>()
                .join("; ");
            self.finish_harness_owned_tool_with_display_error(
                &batch.owner,
                call,
                name,
                ty,
                format!("Route change committed; {summary}"),
                None,
                Some(batch.display.finished(copied, Some(label))),
            );
        } else {
            self.finish_harness_owned_tool_with_cbor_result(
                &batch.owner,
                call,
                name,
                ty,
                batch.result,
                Some(batch.display.finished(copied, None)),
            );
        }
    }
}
