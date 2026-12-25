# SPEC-tau-harness-peer-routing: Best-effort typed peer routing

## Record justification

Peer delivery spans runtime discovery, typed socket RPC and callback
authentication, target admission, durable receive and sender projections,
post-commit acknowledgement, and crash cleanup. This spec describes the
best-effort contract across those components. Connected peer input requires
eligible loaded mains and does not trigger agent creation.

The harness-owned `message` tool accepts bare `&<session-id>` and the exact-agent
form `[&]<session-id>/[@]<agent-id>`, where `&` and `@` are independently optional.
A plain agent id remains local.

Both harnesses require protocol major 30 for remote discovery, consent,
selection, submission and callback. Each applies startup policy to the same
ordered sender and recipient roots. No grant means no access, even between
different sessions in one project. Listing the current session is local.
Replies need an independent reverse grant. Remote connection and assignment
queries require at least one commonly permitted direction. Local revoke and
clear work offline.

Before disclosing availability, consent, membership or selection, the target
checks the caller's claim and confirms the fresh request with its live owner.
The callback binds both sessions and the exact operation, including selectors
and offered directions, and consumes the pending request once. It does not
require a reverse grant. Denied peers look unavailable.

An eligible loaded main can send directly to an
unconnected session's eligible loaded canonical main using a bare session
address or an exact address naming that main. If the send is
authorized and no receive assignment exists, Tau
commits one receive to the target session's eligible loaded canonical main.
When an authorized exact-worker send falls back to main, the receive
records that worker as `intended_recipient`; main is the actual recipient. Both sessions' operator policies must allow the send, and
neither session may have a connection decision for the other. Tau pins both
mains for each send and binds callback authentication to the original recipient
address and message body. The send itself neither saves connection consent nor
grants worker authority.

Either main can independently assign messages from that exact
peer main to one loaded local worker. The assignment binds the same creation
identities and generation as a worker lane. For direct and connected sends,
Tau follows the assignment for both bare session addresses and exact main
addresses. An exact worker address must match the assigned recipient. Tau
rejects stale or conflicting selections. If the explicit address names someone
other than the actual recipient, Tau records it as `intended_recipient`.

The worker can reply to the pinned main using a bare session or exact main
address without a reciprocal grant. Tau selects the recipient using the worker's
own identity. A rule for the worker's main does not redirect the reply, but a
conflicting rule for the worker blocks it. Both the worker and the delegating
main need live message access. Tau rechecks sender authority at callback and
the receiver's selection at commit. A local revoke removes assignments for that
peer.

If a worker tries to message a bare peer session or an exact peer actor
without a local grant, Tau commits the unsent text as an ordinary activating
local note to the worker's loaded local main and returns a send error. Tau
makes no delivery attempt to the peer and retains no send. If the local commit
fails, the error does not claim local delivery. An existing targeted denial
blocks repeat attempts to that exact actor without notifying main again.

When main adds, removes, or changes a route directed to a worker, Tau wakes
that worker with an ordinary local note. Each note describes the route change,
independent of any send attempt. There is no request ID or bilateral approval
exchange. After a grant, the worker must make a fresh send.

Each exact worker assignment binds the creation identities of both mains and
both workers.
It grants the local worker permission to send to that exact peer worker.
A bare session address does not use this grant.
Reciprocal live assignments deliver directly. If the receiver has no matching rule, the receiver
can commit the message to its main instead. The tool reports failed worker
delivery after main acknowledges receipt. Both the sender's grant and the intended
worker creation remain pinned. An inbound denial blocks delivery. Targeted
outbound denials do not select or redirect incoming messages.

Connected cross-session input requires two matching
affirmative decisions bound to both canonical main creation identities and
grant generations. Session discovery is separate from connection consent. The harness rejects
raw ordinary requests even if they name a valid session.

Each receiver uses the authenticated sending session and agent to choose its
own local target, defaulting to its loaded canonical main. An authorized exact
worker address with no receive assignment commits one receive to that main. The
header records the named worker in authenticated `intended_recipient` metadata,
separate from the actual recipient. A canonical main may
delegate its entire messaging capability for one exact remote actor lane to one
loaded local worker. A matching assignment delivers directly to the worker;
a stale or mismatching assignment fails without main fallback.

The receiver can use `&A` to forward or deny messages
from authenticated senders in session A by default. An exact actor rule takes
precedence even if it is stale. A session forward binds both mains and the
local worker. It grants the same send access as an exact main assignment only
while it is the selected rule for the peer main. Targeted send denials still
apply. Receiving a message from a worker through the default does not grant
send access to that worker. The sender still needs an exact worker grant, and
the selected worker must match the pinned destination.

Content-free selection and authentication use existing agents only. See
[SPEC-session-main-agent](../../../specs/SPEC-session-main-agent.md).

Remote routing uses cooperative same-UID Tau IPC. Callback correlation proves
that the claimed sender harness owns a matching live pending request and binds
sender session/agent, recipient authority, kind, and body. It prevents accidental
misrouting and unintended spend; it is not an ACL against malicious same-user
processes. Peer text remains escaped agent-authored model input, never a
harness/system instruction.

Targeted lookup derives one full-BLAKE3 claim from the exact session id.
The claim specifies how many leading hex digits of the session key to use in
the socket name. An absent or safely unlocked claim linearizes as not running.
A contended claim must contain the exact session identity and its socket
must complete exact-session admission; unavailable, malformed, or mismatched
contended state is incomplete and never falls back to PID or catalog scanning.
Only a daemon holding the session claim may reclaim its stale socket. Listing
alone performs bounded claim-directory traversal. A traversal failure makes the
snapshot incomplete, while an individual failed or timed-out probe preserves
already verified compatible peers and marks the result `scan_truncated`.
Outbound and inbound socket jobs retain bounded global admission and absolute
deadlines. A 64 KiB message limit bounds accepted peer text. Disconnect and
final daemon shutdown cancel live work; generation-tagged completions cannot
enter a retired runtime.
An admitted worker can wait briefly for local lookup or claim-capture capacity
under its original deadline. The wait only retries admission, not a lookup
result or a peer exchange.
Claim listing and opted-in peer probing share one whole-call deadline. A timed
out or failed opted-in probe is omitted without suppressing successfully
verified peers, and each candidate exchange has a smaller bound within that
whole-call deadline. Candidate scheduling probes the caller's current session
first, then remaining claims in session-id order, so deadline pressure does not
hide the caller behind unrelated failed peers. Cancellation is rechecked after
claim reads and before socket I/O. Exact identity probes are quarantined
diagnostic clients and do not count as completed UIs.

The target admits input before receive publication. Each endpoint accepts at most 32 queued inputs, 256 KiB of queued peer body including parked receives, and 60 inputs per rolling minute. Live source, target, connection and selection are fenced through confirmation. Revocation removes connected and delegated worker authority. While either session retains an unmatched connection decision, delivery fails closed. Once both sessions revoke, their mains can resume direct messaging if both operator policies allow it. Replay restores local policy without contacting the other side.

A successful ACK identifies the actual committed recipient. Delivery to main
with `intended_recipient` commits an ordinary receive. For an exact
worker-to-worker send, this ACK produces a failed tool result that names main
as the actual recipient, identifies the worker who did not receive the message,
and warns against resending. Other sends that reach main with
`intended_recipient` do not fail on that account. The sender projection records
the actual delivery. The harness creates no new review holds.
Retained review resolution and historical ACK dispositions
follow [SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

After validation and endpoint selection, the target enqueues the exact
`AgentMessageReceived` projection but does not acknowledge it. A bounded
sender notice, when present, is authenticated by the connected callback together with the body and routing fields.
The target then snapshots its own configured incoming
notice into the receive projection. Each notice is limited to 64 KiB, and body
plus both notices consume the existing queued-byte admission budget.
The recipient-local notice is never included in the acknowledgement or sender
projection.
The bounded
in-memory, generation-bound continuation acknowledges only from the
post-acceptance commit hook. Here commit means bounded persistence admission and
the authoritative in-memory fold; it does not wait for filesystem I/O.
Interception rejection, admission failure,
target disappearance, disconnect, or shutdown before commit fails or removes
the continuation without success. Only confirmed acknowledgement permits the
sender's `AgentMessageSent` projection. The same-loop post-commit reaction
transfers queued byte ownership and installs any payload-free live wake before
issuing the ACK, but durable receive commit remains the ACK authority; provider
dispatch and response are not prerequisites. Exact transcript placement and
activation are specified by
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).
The append/sync crash boundary is governed by
[SPEC-semantic-journal-writeback-durability](../../../specs/SPEC-semantic-journal-writeback-durability.md).
If receive cancellation removes an already-delivered interception request, the
responder is bypassed until one stale reply is consumed without action. A
replacement registration remains suspended, no timeout applies, and disconnect
resets the connection as specified by
[SPEC-tau-harness-event-processing](SPEC-tau-harness-event-processing.md).

Delivery is best-effort at-least-once, not distributed exactly-once. A crash or
transport loss after receive commit but before acknowledgement is indeterminate;
retry may duplicate the receive occurrence and live model work. There is no cross-session WAL, restart resumption,
or global deduplication index. Crash ambiguity may duplicate prompts, agents, model work,
and spend. An ACK or provider effect can also escape after live acceptance and
before worker persistence, then survive a crash that loses the journal fact.
Immediately before receive commit, the harness revalidates main authority when
applicable, provider/model/skill availability, the selected assignment when present,
endpoint liveness, and runtime generation. Authority loss fails the request;
the harness never selects a replacement main or worker.
