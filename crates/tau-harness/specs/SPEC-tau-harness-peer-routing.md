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

Protocol 29.20 is the minimum for direct messaging. On current binaries, an
eligible loaded main can send an ordinary message to an unconnected session's
current eligible loaded main using the bare session address or that main's exact
address. The direct path requires both sessions' operator policies to allow the
send and neither session to have a connection decision for the other. Tau pins
both mains for each send and binds the callback authentication to the original
recipient address and message body. Tau saves no connection consent and grants
no worker authority for these sends.

On protocol 29.22, each main can assign an exact remote worker lane to one
local worker without a session connection. Each local assignment binds the
creation identities of the remote main and worker. Delivery requires live
reciprocal assignments for the same two mains and two workers. The harness
checks both assignment generations and that both workers are loaded during
selection, callback, and receiver commit. If the assignments do not match,
delivery fails rather than redirecting to another worker or a main. Clearing
or replacing a local assignment invalidates its old pins.

On protocol 29.24, an eligible worker can request a missing exact route. Tau
commits the undelivered text to the worker’s own main and returns an error.
The request creates no send fact, attachment grant, or retained delivery.
The worker must make a fresh call after approval.

Only a confirmed local assignment can trigger a metadata-only request to the
remote main. Each harness confirms the other side’s current request or decision
through a separate exact-session callback. A current reciprocal assignment
satisfies its side of the exchange without another approval. The requesting
worker gets the bilateral result or rejection. If the exchange is lost, a
main can retry it with `route notify(request)`, even after a restart.

Connected cross-session input requires two matching
affirmative decisions bound to both canonical main creation identities and
grant generations. Session discovery and review approval are separate from
connection consent. Both peers must support protocol 29.18. The harness rejects
raw ordinary requests even if they name a valid session.

Each receiver uses the authenticated sending session and agent to choose its
own local target, defaulting to its loaded canonical main. An exact address
requires the selected target to match. A canonical main may delegate its entire
messaging capability for one exact remote actor lane to one loaded local worker.
The harness rejects delivery if the target is missing or has changed.
Content-free selection and authentication use existing agents only. See
[SPEC-session-main-agent](../../../specs/SPEC-session-main-agent.md).

Remote routing uses cooperative same-UID Tau IPC. Callback correlation proves
that the claimed sender harness owns a matching live pending request and binds
sender session/agent, recipient authority, kind, and body. It prevents accidental
misrouting and unintended spend; it is not an ACL against malicious same-user
processes. Peer text remains escaped agent-authored model input, never a
harness/system instruction.

Targeted runtime lookup derives one full-BLAKE3 claim and socket pair directly
from the exact session id. An absent or safely unlocked claim linearizes as not
running. A contended claim must contain the exact session identity and its socket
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
Claim listing and opted-in peer probing share one whole-call deadline. A timed
out or failed opted-in probe is omitted without suppressing successfully
verified peers, and each candidate exchange has a smaller bound within that
whole-call deadline. Candidate scheduling probes the caller's current session
first, then remaining claims in session-id order, so deadline pressure does not
hide the caller behind unrelated failed peers. Cancellation is rechecked after
claim reads and before socket I/O. Exact identity probes are quarantined
diagnostic clients and do not count as completed UIs.

The target admits input before receive publication. Each endpoint accepts at most 32 queued inputs, 256 KiB of queued peer body including parked receives, and 60 inputs per rolling minute. Live source, target, connection and selection are fenced through confirmation. Revocation removes connected and delegated worker authority. While either session retains an unmatched connection decision, delivery fails closed. Once both sessions revoke, their mains can resume direct messaging if both operator policies allow it. Replay restores local policy without contacting the other side.

Live reciprocal worker assignments bypass per-message review for that pair.
Otherwise, by default, the sending session holds outgoing worker messages
after content-free selection, and the receiving session holds incoming worker
messages after callback authentication. The receiver may hold the message at
its main pending release to the selected worker. Disabling a review gate
changes only that session's gate. Main-selected incoming traffic, local
messages, CLI input, watches, and connection control do not require worker review.

Typed message and release receipts use optional headers and an optional payload,
following the shared text contract in
[SPEC-context-output-formatting](SPEC-context-output-formatting.md#canonical-tool-text);
their acceptance and retained-receipt meaning is defined by
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).
The committed main receive and ACK report accepted-for-review, never worker
delivery, and do not await model execution. The sender projection retains both
the actual main and intended worker.

Only the currently available bound main may release an immutable retained review
by its owning journal and accepted event sequence. Release revalidates the original
worker, admission, current main authority, tool ownership, and exact retained facts
at commit. It cannot change sender, body, notices, or target. The worker receives
original peer provenance plus separate approval metadata. A retained linked worker
receipt establishes completed inbound release. Main-owned immutable decisions
carry one-message, exact-direction or exact-conversation approval, or rejection;
outbound acceptance has a separate main-owned completion fact. Local guidance
commits separately before release of the referenced message. Both coordinators'
gates remain independent, and neither waits for the other's model decision. See
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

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
applicable, provider/model/skill availability, original intended-worker liveness,
endpoint liveness, and runtime generation. Authority loss fails the request;
the harness never selects a replacement main or worker.
