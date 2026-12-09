//! Prepare one ordinary send without transmitting its body, then either
//! retain it for local review or submit on the original selected socket.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use tau_proto::peer_consent::{PeerConsentProbe, PeerConsentSnapshot, PeerEndpoint};
use tau_proto::peer_lane::{
    ConnectedPeerRequest, HeldPeerTarget, PeerLaneOperation, PeerLaneQuery,
};
use tau_proto::{
    AgentMessageKind, ExternalAgentMessageRecipient as Recipient, ExternalAgentMessageRequest,
    ObservationId,
};

use super::peer_consent_io::{AdmittedSocket, observe};
use super::peer_direct::recipient_matches_main;
use super::peer_lane_selection::PeerSender;
use super::subagents_tool::{ExternalMessageToolCompletion, PeerIoPermit};
use super::{Harness, PendingExternalAgentMessageAuth};
use crate::event::{
    ExternalMessageAcceptance, ExternalMessageDeliveryError, ExternalMessageToolCompletedCommand,
    HarnessCommand, HarnessEvent,
};

pub(crate) type ObservedPeer = Result<(PeerConsentSnapshot, AdmittedSocket), &'static str>;

#[derive(Eq, PartialEq)]
enum Author {
    Request(Box<super::route_exchange::RequestAuthor>),
    Main(PeerEndpoint, u64),
    Workers(Box<super::worker_route::WorkerAuthor>, Option<PeerSender>),
    Connected(PeerSender),
}

impl Author {
    fn selection(
        &self,
        snapshot: PeerConsentSnapshot,
        recipient: &Recipient,
    ) -> Result<super::Submission, &'static str> {
        let target = snapshot
            .selection
            .ok_or("peer connection or sender lane is inactive");
        match self {
            Self::Request(_) => Err("no eligible remote worker for this request"),
            Self::Main(origin, _) => {
                let target = target?;
                let destination = snapshot.endpoint.ok_or("peer main unavailable")?;
                if snapshot.consent.is_some()
                    || target.target != destination.main
                    || target.assignment.is_some()
                    || !recipient_matches_main(recipient, &destination.main.agent)
                {
                    return Err("peer does not accept direct main messages");
                }
                Ok(super::Submission::Direct(
                    super::peer_direct::DirectLanding {
                        worker: None,
                        origin: origin.clone(),
                        destination,
                        selected: target,
                    },
                ))
            }
            Self::Workers(w, _) if snapshot.worker_selection.is_some() => w
                .pin(
                    snapshot.endpoint,
                    snapshot.worker_selection.expect("checked selection"),
                )
                .map(super::Submission::Direct)
                .ok_or("reciprocal worker route unavailable"),
            Self::Workers(_, None) => Err("reciprocal worker route unavailable"),
            Self::Workers(_, Some(sender)) | Self::Connected(sender) => {
                let grant = snapshot.consent.ok_or("peer consent required")?;
                if snapshot.endpoint.as_ref() != Some(&grant.local.owner) {
                    return Err("peer owner changed");
                }
                sender
                    .pin(grant, target?, recipient)
                    .map(super::Submission::Connected)
                    .ok_or("remote policy did not authorize the selected lane")
            }
        }
    }
}

/// Local selection continuation. The bounded permit remains held until
/// refusal, review retention, or actual submission completion.
pub(super) struct Selection {
    /// Entire original operation, still local during lookup.
    request: ExternalAgentMessageRequest,
    /// Exact local author and authority that requested the lookup.
    sender: Author,
    /// Eligible requester pinned before either content-free lookup.
    requester: Option<super::route_exchange::RequestAuthor>,
    /// Tool waiting for either local retention or remote disposition.
    call: ExternalMessageToolCompletion,
    /// Actual release reference for a retained occurrence, absent for new
    /// sends.
    release: Option<tau_proto::PeerMessageReviewReference>,
    /// Exact participants selected before retention; absent on old raw reviews.
    held: Option<Box<HeldPeerTarget>>,
    /// Initial local admission time.
    received: Instant,
    /// One of the globally bounded outgoing operations.
    permit: PeerIoPermit,
    /// Live cancellation, never replayed.
    canceled: Arc<AtomicBool>,
}

impl Harness {
    fn peer_author(&self, request: &ExternalAgentMessageRequest, retained: bool) -> Option<Author> {
        let connected = self.peer_sender(
            &request.sender_id,
            &request.recipient_session_id,
            &request.recipient,
        );
        if !retained
            && let Some(w) = self.worker_author(
                &request.sender_id,
                &request.recipient_session_id,
                &request.recipient,
            )
        {
            return Some(Author::Workers(Box::new(w), connected));
        }
        if let Some(sender) = connected {
            return Some(Author::Connected(sender));
        }
        if !retained
            && let Some(a) = self.request_author(
                &request.sender_id,
                &request.recipient_session_id,
                &request.recipient,
            )
        {
            return Some(Author::Request(Box::new(a)));
        }
        if retained {
            return None;
        }
        self.direct_author(&request.sender_id, &request.recipient_session_id)
            .map(|(endpoint, load)| Author::Main(endpoint, load))
    }
    pub(super) fn begin_connected_send(
        &mut self,
        request: ExternalAgentMessageRequest,
        call: ExternalMessageToolCompletion,
        retained: Option<Option<Box<HeldPeerTarget>>>,
        received: Instant,
        permit: PeerIoPermit,
    ) -> Result<(), String> {
        if request.kind != AgentMessageKind::Message
            || request.message.body().trim().is_empty()
            || request.message.content_bytes() > 64 * 1024
        {
            return Err("peer message must be ordinary, nonempty and at most 64 KiB".into());
        }
        let sender = self
            .peer_author(&request, retained.is_some())
            .ok_or("no current peer grant for this sender and destination")?;
        let release = retained
            .as_ref()
            .map(|_| {
                self.peer_review_for_call(&call.call_id)
                    .ok_or("original release unavailable")
            })
            .transpose()?;
        let id = ObservationId::random();
        let canceled = Arc::new(AtomicBool::new(false));
        self.peer_messaging
            .peer_io_cancellations
            .retain(|c| c.strong_count() > 0);
        self.peer_messaging
            .peer_io_cancellations
            .push(Arc::downgrade(&canceled));
        let requester = if matches!(sender, Author::Request(_) | Author::Workers(..)) {
            self.request_author(
                &request.sender_id,
                &request.recipient_session_id,
                &request.recipient,
            )
        } else {
            None
        };
        let eligibility = match (&request.recipient, &requester) {
            (Recipient::Exact(target), Some(a)) => Some(PeerLaneOperation::RequestMember {
                target: target.clone(),
                author: a.worker.0.clone(),
            }),
            _ => None,
        };
        let (counterparty, lane) = match &sender {
            Author::Request(a) => (a.owner.0.clone(), None),
            Author::Main(endpoint, _) => (endpoint.clone(), None),
            Author::Workers(w, None) => (w.origin.clone(), None),
            Author::Workers(_, Some(s)) | Author::Connected(s) => (
                s.grant.local.owner.clone(),
                Some(Box::new(PeerLaneQuery {
                    grant: s.grant.clone(),
                    operation: PeerLaneOperation::Select(s.actor.clone()),
                })),
            ),
        };
        let probe = PeerConsentProbe {
            worker: match &sender {
                Author::Request(_) => eligibility.clone(),
                Author::Workers(w, _) => Some(PeerLaneOperation::Select(w.worker.target.clone())),
                _ => None,
            },
            request: id,
            counterparty,
            lane,
        };
        let fallback = if let Author::Workers(_, connected) = &sender {
            eligibility.map(|op| {
                (
                    connected.clone(),
                    request.recipient.clone(),
                    PeerConsentProbe {
                        request: ObservationId::random(),
                        counterparty: probe.counterparty.clone(),
                        worker: Some(op),
                        lane: None,
                    },
                )
            })
        } else {
            None
        };
        let peer = request.recipient_session_id.clone();
        self.peer_messaging.selecting.insert(
            id,
            Selection {
                request,
                requester,
                sender,
                call,
                release,
                held: retained.flatten(),
                received,
                permit,
                canceled: canceled.clone(),
            },
        );
        let tx = self.runtime_io.tx.clone();
        let policy = self.config.accepted_harness_settings.inter_session.clone();
        std::thread::spawn(move || {
            let result = observe(&peer, probe, &policy, &canceled).and_then(|original| {
                if original.0.worker_selection.is_none()
                    && let Some((connected, recipient, fallback)) = fallback
                    && !connected.is_some_and(|sender| {
                        let snapshot = &original.0;
                        snapshot
                            .consent
                            .as_ref()
                            .zip(snapshot.selection.as_ref())
                            .is_some_and(|(grant, target)| {
                                snapshot.endpoint.as_ref() == Some(&grant.local.owner)
                                    && sender
                                        .pin(grant.clone(), target.clone(), &recipient)
                                        .is_some()
                            })
                    })
                    && original
                        .1
                        .revision
                        .is_some_and(|v| v.supports_route_requests())
                {
                    drop(original);
                    observe(&peer, fallback, &policy, &canceled)
                } else {
                    Ok(original)
                }
            });
            let _ = tx.send(HarnessEvent::Command(HarnessCommand::PeerSendSelected(
                id,
                Box::new(result),
            )));
        });
        Ok(())
    }

    pub(super) fn peer_send_selected(&mut self, id: ObservationId, observed: ObservedPeer) {
        let Some(s) = self.peer_messaging.selecting.remove(&id) else {
            return;
        };
        if s.call.session_generation != self.session_runtime.current_session_generation
            || self
                .tool_routing
                .tool_runtime
                .tool_agents
                .get(&s.call.call_id)
                != Some(&s.call.conversation_id)
        {
            return;
        }
        if let Ok((snapshot, _)) = &observed
            && snapshot.member.is_some()
            && let Some(a) = &s.requester
            && matches!(s.sender, Author::Request(_) | Author::Workers(..))
        {
            let call = (
                s.call.call_id.clone(),
                s.call.tool_name.clone(),
                s.call.tool_type,
            );
            if let Err(err) =
                self.materialize_peer_route_request(a, &s.request, snapshot.clone(), call)
            {
                self.finish_harness_owned_tool_with_error(
                    &s.call.conversation_id,
                    s.call.call_id,
                    s.call.tool_name,
                    s.call.tool_type,
                    err,
                    None,
                );
            }
            return;
        }
        let outcome = observed.and_then(|(snapshot, socket)| {
            if self.peer_author(&s.request, s.release.is_some()).as_ref() != Some(&s.sender)
                || s.release
                    .as_ref()
                    .is_some_and(|r| !self.review_continuation_is_live(r))
            {
                return Err("peer sender authorization changed");
            }
            let pin = s.sender.selection(snapshot, &s.request.recipient)?;
            if let Some(held) = s.held.as_deref()
                && !matches!(&pin,super::Submission::Connected(p) if p.held_target()==*held)
            {
                return Err("retained peer identity changed");
            }
            Ok((pin, socket))
        });
        let (pin, socket) = match outcome {
            Ok(value) => value,
            Err(reason) => {
                if let Some(source) = &s.release {
                    self.fail_peer_review(source, reason);
                } else {
                    self.finish_harness_owned_tool_with_error(
                        &s.call.conversation_id,
                        s.call.call_id,
                        s.call.tool_name,
                        s.call.tool_type,
                        reason.into(),
                        None,
                    );
                }
                return;
            }
        };
        let r = &s.request;
        if let super::Submission::Connected(ref connected) = pin
            && s.release.is_none()
            && !pin.is_worker_pair()
            && self
                .config
                .accepted_harness_settings
                .inter_session
                .review_direct_messages
            && self.main_agent_id() != Some(&r.sender_id)
            && !self.peer_review_permits(
                &r.sender_id,
                &r.recipient_session_id,
                &connected.selected.target.agent,
                true,
            )
        {
            let caller = s.call.conversation_id.clone();
            let call_id = s.call.call_id.clone();
            let name = s.call.tool_name.clone();
            let ty = s.call.tool_type;
            let r = s.request;
            if let Err(e) = self.retain_outbound_review(
                r.sender_id,
                r.recipient_session_id,
                Recipient::Exact(connected.selected.target.agent.clone()),
                Some(Box::new(connected.clone())),
                r.message_id,
                r.sender_notice,
                r.message,
                s.call,
                r.delivery_delay,
                s.received,
            ) {
                self.finish_harness_owned_tool_with_error(&caller, call_id, name, ty, e, None);
            }
            return;
        }
        self.peer_messaging.pending_external_message_auth.insert(
            r.message_id.clone(),
            PendingExternalAgentMessageAuth {
                pin: Some(Box::new(super::peer_messaging::ActivePeerSend {
                    sender_incarnation: match &s.sender {
                        Author::Request(_) => unreachable!("request cannot submit"),
                        Author::Main(_, load) => *load,
                        Author::Workers(w, _) => w.worker.incarnation,
                        Author::Connected(sender) => sender.incarnation,
                    },
                    selection: pin.clone(),
                    conversation: s.call.conversation_id.clone(),
                    call: s.call.call_id.clone(),
                    generation: s.call.session_generation,
                    release: s.release,
                })),
                delivery_delay: r.delivery_delay,
                capability: r.capability.clone(),
                sender_session_id: r.sender_session_id.clone(),
                sender_id: r.sender_id.clone(),
                recipient_session_id: r.recipient_session_id.clone(),
                recipient: r.recipient.clone(),
                kind: r.kind,
                sender_notice: r.sender_notice.clone(),
                message: r.message.clone(),
            },
        );
        let policy = self.config.accepted_harness_settings.inter_session.clone();
        let tx = self.runtime_io.tx.clone();
        std::thread::spawn(move || {
            let result = transmit(socket, &s.request, pin, &policy, &s.canceled);
            let r = s.request;
            let c = s.call;
            let completion = ExternalMessageToolCompletedCommand {
                delivery_delay: r.delivery_delay,
                _permit: Some(s.permit),
                conversation_id: c.conversation_id,
                session_generation: c.session_generation,
                call_id: c.call_id,
                tool_name: c.tool_name,
                tool_type: c.tool_type,
                result,
                protocol_warning: None,
                details: c.details,
                auth_message_id: r.message_id,
                auth_capability: r.capability,
                publish_sent: true,
                sender_id: r.sender_id,
                recipient_session_id: r.recipient_session_id,
                kind: r.kind,
                sender_notice: r.sender_notice,
                message: r.message,
            };
            let _ = tx.send(HarnessEvent::Command(
                HarnessCommand::ExternalMessageToolCompleted(Box::new(completion)),
            ));
        });
    }
}

fn transmit(
    mut socket: AdmittedSocket,
    request: &ExternalAgentMessageRequest,
    pin: super::Submission,
    policy: &tau_config::inter_session_policy::InterSessionPolicy,
    canceled: &AtomicBool,
) -> Result<ExternalMessageAcceptance, ExternalMessageDeliveryError> {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use tau_proto::{HarnessInputMessage, HarnessOutputMessage};
    let failure = || {
        ExternalMessageDeliveryError::Local(
            "connected peer submission failed or is uncertain".into(),
        )
    };
    let remaining = || {
        socket
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|_| !canceled.load(Ordering::Acquire))
            .ok_or_else(failure)
    };
    if !crate::runtime_dir::message_target_still_permitted(
        &socket.target,
        policy,
        socket.deadline,
        canceled,
    ) {
        return Err(ExternalMessageDeliveryError::Local(
            "selected peer no longer permitted".into(),
        ));
    }
    let target = pin.selected().target.agent.clone();
    let main = match &pin {
        super::Submission::Connected(p) => p.destination.local.owner.main.agent.clone(),
        super::Submission::Direct(_) => target.clone(),
    };
    socket
        .peer
        .set_write_timeout(remaining()?)
        .map_err(|_| failure())?;
    socket
        .peer
        .send(&match pin {
            super::Submission::Connected(pin) => {
                HarnessInputMessage::ConnectedPeerMessage(Box::new(ConnectedPeerRequest {
                    pin,
                    request: request.clone(),
                }))
            }
            super::Submission::Direct(pin) => HarnessInputMessage::DirectPeerMessage(Box::new(
                tau_proto::peer_lane::DirectPeerRequest {
                    pin,
                    request: request.clone(),
                },
            )),
        })
        .map_err(|_| failure())?;
    loop {
        match socket
            .peer
            .recv_timeout(remaining()?.min(Duration::from_millis(100)))
            .map_err(|_| failure())?
        {
            tau_socket::SocketReceive::Timeout => {}
            tau_socket::SocketReceive::Message {
                message: HarnessOutputMessage::ExternalAgentMessageResult(result),
            } if result.request_id == request.request_id => {
                if let Some(e) = result.failure {
                    return Err(ExternalMessageDeliveryError::Target(e));
                }
                let actual = result.recipient_id.ok_or_else(failure)?;
                if result.started
                    || match &result.review_recipient {
                        None => actual != target,
                        Some(worker) => worker != &target || actual != main || actual == target,
                    }
                {
                    return Err(failure());
                }
                return Ok(ExternalMessageAcceptance {
                    recipient_id: actual,
                    review_recipient: result.review_recipient,
                });
            }
            _ => return Err(failure()),
        }
    }
}
