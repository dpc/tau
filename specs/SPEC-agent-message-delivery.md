# SPEC-agent-message-delivery: Agent-message delivery and transcript projection

## Record justification

Agent-message behavior spans protocol events and peer RPC, harness admission and post-commit activation, core journal folding and branch placement, provider context assembly, watch lifecycle, checkpoint/compaction ownership, and cold replay, so no one component can describe the end-to-end authority, ordering, and liveness contract coherently.

## Authority and occurrence identity

`AgentMessageSent` is the sender-owned durable projection and
`AgentMessageReceived` is the recipient-owned durable projection. Their typed
sender, session, recipient, kind, structured watch state, optional configured
notice snapshots, and unescaped body are the content authority. A cross-session
sender projection may carry its sender-session notice; the recipient projection
carries that authenticated sender notice and its own recipient-local notice.
They remain separate from extension-owned `message.*` facts.

Each event accepted into an owning agent journal creates exactly one canonical
semantic projection for its direction. Its identity is:

- `message_id` for logical sender/recipient, UI, and peer-RPC correlation;
- the owning journal plus `durable_event_seq` for one accepted occurrence;
- direction for inbound/outbound distinction, including self-send;
- `NodeId` for the occurrence's materialized branch position; and
- peer `request_id` and capability only for live callback authentication.

The harness-owned `message` tool accepts local agent, local session,
remote session, remote agent, and local CLI final-response recipient forms. The exact raw recipient
`user` is unsupported and fails before routing or creating either durable
projection.

## Peer delivery and historical review receipts

Ordinary peer sends and receives record the bare session or exact agent address
the sender used separately from the actual recipient. Sender history uses the
original address for “to” and shows the actual recipient when they differ.
An absent address leaves the historical delivery evidence unchanged. A local copy
keeps the original address and computes `intended_recipient` against the worker
that receives the copy. For older records, use only a known mismatch. Never
infer an exact main address.

Message and release receipts follow
[SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md).
Direct acceptance identifies the actual recipient and `msg_id`; it does not
confirm inference or reply completion. If an authorized send names a worker and
the receiver has no assignment for the authenticated sender, the receiver
commits one receive to canonical main. If an exact address names someone other
than the actual recipient, authenticated `intended_recipient` records the named
agent. This includes a message addressed to main that reaches its delegate. The
metadata grants no authority and schedules no worker delivery. When a receiver
reroutes an exact worker-to-worker send to main, the sender waits for main's
ACK, records the committed delivery to main, and reports failed delivery to the
worker. The sending worker should not retry automatically.
Selection and authorization follow
[SPEC-tau-harness-peer-routing](../crates/tau-harness/specs/SPEC-tau-harness-peer-routing.md).

Native handoff requires the original resource fingerprint from a pinned
selection. The fingerprint binds the configured locator, scope, session, and
recipient. For live resources, it also binds the connection incarnation. Reusing
a locator for a different resource cannot transfer an older message to that
resource.

Canonical main can hand off one retained inbound peer message or addressed
native delivery when assigning a route. If main omits the source, Tau uses the
exact sender. A broader native route must cover the sender within the same
authenticated bridge catalog, installation, and lifetime. The assignment
binds the issuer's journal and the occurrence sequence. Tau commits the policy
before the independent activating change note and local receive. A peer copy
preserves the authenticated sender and notices. For native deliveries, main
forwards the participant content and source under its own local identity,
without duplicating native acceptance or extending reply authority. Neither
path updates the sender receipt or schedules replay. Tau accepts a copy retry
only for the matching active generation. A retained worker receive for that
generation suppresses duplicate retries, even before placement.

New sends do not create inbound or outbound review holds. Historical
`accepted_for_review` receipts still identify the actual main and the intended
worker's pending state; they are not worker delivery receipts. An outbound
hold with `remote_delivery: not_sent` does not establish remote acceptance.
`message_release` and `message_reject` apply only to retained historical holds.

A release reference is the main journal identity plus `durable_event_seq`.
`message_id` is not a release identity: transport retries may create distinct
review occurrences with identical logical IDs. Source lookup includes retained
hidden branches and deferred entries, not just current provider context.
Compaction or head selection does not consume or retarget a retained source.

Only the session's currently available canonical main may release its source.
Release derives all message facts from retained history and accepts no replacement
sender, target, body, or original-notice arguments. Worker delivery preserves the
original authenticated peer identities and notice snapshots and adds typed main
approval metadata. Rendering keeps peer content inside the existing registered
internal envelope; payload text cannot supply review or approval authority.

The canonical main commits an immutable decision before dependent delivery.
Historical decisions and permissions remain readable; they cannot authorize
new sends or override current routing and transport policy.

Tau cannot release an
unpinned legacy bare outbound hold without a recorded remote acceptance because
it lacks the original remote main's identity. An undecided hold remains
rejectable. A completed acceptance receipt remains readable without a resend.

Optional release guidance and mandatory rejection explanations are separate
local-main messages to the local worker: the receiver for inbound reviews and
the sender for outbound reviews. They use the registered `agent_message` envelope
and typed review disposition, never the original peer envelope. Guidance commits
before release of the referenced original. Rejection never delivers that original
and never sends the explanation to the remote side. An inbound remote sender
already observed review acceptance; there is no later remote rejection callback.

Decision, local notice receipt, and delivery are independent publication phases.
Retrying identical decision arguments resumes missing phases; conflicting decisions
are rejected. A linked worker receive records completed inbound release. A
main-owned outbound acceptance transition records completed outbound release and
distinguishes remote review acceptance from worker delivery. Live append and cold
replay rebuild decisions, permissions and receipts independently of branch selection.
Replay does not send, release, or rerun a review. A retained notice
receipt prevents duplicate guidance on retry.
If the original worker's history is not loaded after restart, release fails
until you load that worker; it does not open a foreign leased journal, revive a
worker, claim non-delivery, or consume the source.

First release completion uses the committed receipt only after worker receive
acceptance, including when that completion arrives late. A retry backed by a
retained worker receipt reports `status: already_delivered`, `receipt: retained`,
and `new_message: false`; it does not assert current worker liveness.

If a historical outbound acceptance recorded remote review, that receipt still
means remote retention, not worker delivery. Replay cannot turn it into a new send.

Review and release inherit ordinary receive admission, interception validation,
post-commit completion, and writeback durability. An append lost before durable
writeback can lose a receipt even if a result escaped. Receipt idempotency depends
on retained history; it does not guarantee global exactly-once delivery or inference.
Remote acceptance followed by loss before the local outbound receipt is
indeterminate; an explicit retry may duplicate remote delivery or paid work.

## Local CLI messages

An exact-session admitted local CLI connection can publish one recipient-side
receive fact without constructing a sender agent or session. Its optional typed
CLI origin distinguishes a one-way message from a single final-response address;
the sender label is not an agent identity. Core folding preserves that provenance
on replay, and the registered `cli_message` envelope explicitly states the reply
policy. Payload text cannot supply or change it.

CLI receipt uses the ordinary recipient admission and durable commit path.
Optional `delivery_delay` is measured from socket frame decode, before admission
and interception. It changes inference readiness, not durable acceptance or
reply capability lifetime. Omission selects agent-message defaults; exact
`Duration::MAX` is pull-only; finite values replace those defaults. A finite
delay that overflows the monotonic clock is rejected before admission.
Delivery acknowledgement precedes any final response on the caller's connection,
including a response submitted while receive publication is pending. Response
addresses are opaque, single-use, receiving-harness-local capabilities, usable
through the existing `message` tool. They exist only for the connection lifetime
and are not restored from journal facts. A reply does not fabricate a sender fact
targeting a nonexistent agent; the ordinary tool arguments and result record it.

Canonical main can explicitly forward a pending final-response address once,
from the consuming turn, to a loaded local worker. When the worker commits the
receive, Tau adds one independent CLI occurrence with the same sender, body,
schema and reply address, plus immediate delivery advice. That commit transfers
the outstanding reminder from main to the worker, which arms it only at its
consuming checkpoint. If publication fails, the obligation stays with main.
Forwarding creates no rule, ACK, new correction budget or replayable socket
authority.

Once a dispatch checkpoint consumes a waiting request, its first successful
ordinary no-tool final in that outer turn with the address still open triggers
a same-turn reminder. The harness challenges that candidate and groups all
such addresses into one reminder after commit. This neither spends a work-status
challenge nor submits the candidate as a reply. Each live address gets at most
one reminder, independent of schema corrections. If navigation abandons
the challenge, Tau skips any unsent reminder and finishes the turn without
closing the reply address. See [SPEC-agent-watch](SPEC-agent-watch.md).

A request that includes a JSON Schema must have a final-response address.
Before recipient admission, the harness compiles the schema and includes its
compact form and the reply instructions in the durable message body. Both
count toward the same 64 KiB limit. Only the reply endpoint validates replies
and tracks attempts. The harness returns a tool error for each invalid reply.
The first two invalid replies leave the address open for correction. The third
consumes the address and reports failure to the caller after the delivery ACK.
The harness sends only valid replies to the caller as response text.
With protocol 29.62 or newer on both the client and the harness, the harness
sends the caller a nonterminal `CorrectionRequested` notice for each
correction. The notice carries only the correction number. The harness sends
these notices after the delivery ACK and before any terminal reply or
failure, even when submissions race publication. Protocol 29.61 supports
validation without these notices. The harness doesn't resend the task when it
requests a correction.

After receipt commits, disconnecting expires the response address without
retracting the message or cancelling recipient work. Replies to missing or
consumed response addresses fail explicitly. Callers can enforce a response
deadline by closing the connection; the harness has no response timer and does
not resend implicitly. If the connection closes after the caller sends the
request but before it receives the delivery ACK, delivery is uncertain.

No delivery-created prompt, tool output, wake, or control event repeats the
body. A self-send creates outbound then inbound occurrences with distinct
journal sequences. An accepted retry may create another occurrence with the
same logical ID. Provider-authored tool arguments and compaction summaries are
not agent-message projections.

## Semantic placement

Live append and replay give the fold the persisted event sequence. After
existing ownership and kind/state validation:

1. An agent tree admits at most one open foreground provider tool round, while
   still allowing one response to request multiple parallel tool calls.
2. While that round is open, provider inference is blocked on every branch. A
   second tool-bearing provider response is rejected before persistence and
   launches no tools.
3. A journal record marked `InferenceDeferredInputV1` opens one exact ordinary
   inference owner. Covered context occurrences are
   `AgentPromptSubmitted`, `AgentUserMessageInjected`, `AgentPromptSteered`,
   `AgentMessageSent`, `AgentMessageReceived`, and successfully projected
   canonical `message.*` facts. This includes nonactivating context notices.
   Control events, compaction events, provider output, tool terminals, and
   standalone-provider work are excluded. While the owner is unresolved, a
   covered occurrence accepted on its branch remains node-less; receipt and
   publication still complete immediately.
4. A non-tool response materializes at the owner's checkpoint head and then
   drains those inputs in durable sequence order. A tool-bearing response
   transfers them to the tool barrier.
5. Without a marked owner or open round, sent and received projections
   materialize at the accepted parent. Historical records use this legacy rule.
6. With an open round, a projection remains pending only when the tool-calling
   assistant is equal to or an ancestor of its accepted parent. Root inputs,
   inputs above the assistant, and sibling-branch inputs materialize immediately
   and are never drained by that round.
7. Once every call has a terminal result, one complete `ToolResults` aggregate
   materializes directly after the tool-calling assistant.
8. Applicable pending agent messages and extension message facts then materialize
   in their common durable acceptance order, while retaining distinct typed
   variants.
9. `AgentPromptTerminated(Canceled | Stale)` closes a marked owner without an
   assistant block and materializes pending inputs from their accepted branch
    positions. This durable closure folds during agent cold replay and is
    available to historical subscribers that select it.

The same rules cover errors, cancellation, and background-result closure. A
tool-calling assistant and its complete result aggregate are indivisible.
Sender projections created by a successful message tool therefore remain on the
active branch after its compact acceptance result. That result includes the stable
message ID and explicitly says that recipient response is not guaranteed.

Only newly marked ordinary checkpoints use inference-owned placement.
Commit-order checkpoints preserve commit-order placement and node IDs. The
private journal marker never enters provider or configured-extension DTOs.

## Canonical provider rendering

Provider assembly renders typed materialized projections, not delivery-created
prompt text:

- outbound ordinary `Message` projections are omitted from the sender's provider
  context;
- local inbound `Message` uses user role and the registered `agent_message`
  family, with a stable `sender` attribute and an exact-close-framed body;
- cross-session inbound `Message` uses `peer_message`, with authenticated
  `sender_session` and `sender_agent` attributes;
- when either configured notice is present, the same peer frame contains
  optional ordered `<notice origin="sender_config" authority="advisory">` and
  `<notice authority="advisory">` nodes around one
  `<message>` body node. Each dynamic value escapes its own exact close before
  the complete peer frame receives its exact-close handling;
- `WatchResponse` and `WatchPrompt` use `agent_update` with distinct `event`
  attributes identifying an observed response or a direct-input notice;
- current provider and work-status kinds render wording reconstructed from their
  structured state; current long-wait kinds render their harness-derived
  threshold; and
- `WatchLifecycle` renders its structured stopped state and reason without a body.

`watch_lifecycle` is present if and only if `kind` is `WatchLifecycle`, and its
ordinary message body is exactly empty.

Display names remain UI-only. Peer bodies remain agent-authored model input, not
harness instructions. Sender notices remain authenticated sender-configured
content, while recipient notices are authenticated recipient-local configured
guidance. Both are advisory and grant no system, authorization, routing, reply,
tool, egress, or identity authority. Model-authored work titles receive trusted-frame visible
escaping before interpolation. Initial and redundant structured watch snapshots render
zero provider blocks.

Semantic header/payload serialization uses `ToolResponse`; headers retain visible
metadata escaping and body LF remains literal while provider controls are escaped.
After normalization the selected outer exact close is neutralized. Nested notices
retain their own exact-close handling; ordinary markup grants no authority. See
[SPEC-tau-proto-provider-data](../crates/tau-proto/specs/SPEC-tau-proto-provider-data.md) and
[SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).

Raw typed message facts are not rewritten. Their current semantic projection is
identical on live append and cold replay, including historical facts. Already
committed replacement or opaque provider bytes are not reinterpreted.

The omission affects provider context only. The sender-owned
`AgentMessageSent` fact remains durable, ordered, replayed, and delivered to
typed UI consumers. It does not alter the original `message` tool call or its
compact acceptance result. An agent recipient retains its authenticated
inbound user-role projection. UI rendering continues to consume the directional
facts under its existing message-display policy. Success reports harness
acceptance with the stable correlation ID; the sender and recipient projections
remain separate under the nontransactional crash boundary below. Success never
promises recipient inference, reply, or completion.

The sender bearer capability authenticates a supplied sender notice together
with the existing request fields. An omitted notice remains acceptable so an
older target can degrade by dropping the additive optional field; a supplied
altered notice fails authentication. On accepted receive, the harness snapshots
its immutable startup `incoming_notice` before durable publication. Sender
history persists only the sender notice; recipient history persists both
notices, and recipient-local text is never relayed back. Same-session and
nonordinary watch/status messages carry neither. Historical missing fields
replay through the prior byte-identical no-notice path; current configuration
never rewrites replay. Each notice is at most 64 KiB UTF-8, and peer queued-byte
admission counts body plus both notices against the existing 256 KiB bound.

Provider-context assembly shows the first nonempty recipient-local notice once
per selected context, across all inter-session senders. Sender-configured notices
remain per-message. The context walk reconstructs suppression from selected transcript entries; it
does not persist a separate record. After compaction, it reconsiders retained
suffix entries. It does not scan or rewrite replacement or opaque provider bytes.
Missing or empty notices consume nothing. Later configured text for the same
scope does not replace the first visible snapshot until the next context.
External endpoint guidance uses the same selection rule with publisher/endpoint
scopes; see [SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md).

## Live activation and waits

After a live activating receive occurrence commits, the harness uses the exact
append outcome rather than searching by logical ID. It synchronizes an
immediately materialized recipient cursor and queues at most one runtime wake
for the durable sequence. A deferred wake is visible to pending-activation and
wait predicates but cannot dispatch until terminal closure resolves its
sequence to the typed node.

The wake is payload-free. It may contain only closed runtime ownership data such
as durable sequence, activation class, eventual node, and peer admission byte
weight. External delivered-message wakes also retain their configured publisher
and message ID for current scheduler reconciliation. It contains no body, display
name, sender-authored instruction, route capability, or second authority claim.

The harness queues input before applying runtime trigger readiness. Each approved
source snapshots harness-owned idle, wait-any, and wait-tool monotonic deadlines;
later input and state changes never reset them. Incoming external message facts
use the original decoded-frame receipt cut and may replace defaults with
`delivery_delay`, including the pull-only MAX sentinel, as specified by
[SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md#harness-prompt-consumer).
Queued UI and configured-extension prompts also use their decoded-frame receipt.
Visible UI input defaults to user-prompt policy; internal notices default to
pull-only. Local agent-message and watch occurrences retain their enqueue receipt
through interception and pending start. CLI input retains its decoded-frame
receipt through the same publication path. Their canonical receive facts carry
optional advice, including MAX, without changing activation classes. Pending
start retains the receipt-based schedule. Peer input uses the receiver's decoded-frame receipt
through callback authentication, pending start, and interception. The capability
authenticates advice together with the original body and route; no sender clock
crosses the network.

An explicit empty UI submit makes the currently admitted selected-branch cohort
immediately eligible, including occurrences with pull-only advice. This
user-authorized exception changes neither their durable advice nor future source
policy, and does not release review-held input. See
[SPEC-tau-harness-activating-input-wait](../crates/tau-harness/specs/SPEC-tau-harness-activating-input-wait.md).

Retained review occurrences own their live receipt independently of scheduler
wakes, decision tools, and selected provider context. Consuming main's wake,
materializing deferred input, compacting, or retrying a release cannot reset that
receipt. Release preserves the original durable advice. Cold release recovers
finite advice as immediately ready and keeps MAX pull-only, without persisting
an `Instant` or starting a new full delay. Guidance is a distinct local occurrence
with its own receipt. Neither due advice nor recovery authorizes release.

For `message` tool calls to local or remote agents, the receiving harness
applies its agent-message policy. One-shot CLI replies go straight to the caller
over the socket and bypass the agent input queue.

Admission, folding, publication, peer acknowledgement, and activation observation
remain immediate. Only a trigger-ready selected-branch wake completes a registered
wait, preempts an otherwise eligible queued tool, enters no-provider failure, or
makes the agent runnable. Readiness is sticky.

Activation classes are:

- ordinary agent input for `Message`, `WatchResponse`, and `WatchPrompt`;
- isolated provider/work-status watch input for noninitial model-visible
  provider and work-status projections and typed lifecycle notifications; and
- no activation for initial or redundant structured watch snapshots.

Ordinary `Message` and `WatchResponse` default to the agent-message policy.
New `WatchPrompt` notices and noninitial `Working` and `Waiting` updates carry
pull-only source advice. Historical receipts keep their original advice.
Other noninitial work, provider, long-wait, and lifecycle notifications use the
status policy. Canonical external message facts use the external-message policy
unless source advice overrides it. Pull-only facts never become ready on their
own. Unclassified and control sources retain immediate behavior.

Explicit message intake never becomes watch-prompt fanout. Isolated current
provider/work-status watch turns retain cascade suppression.

## Checkpoints, branches, and compaction

Dispatch waits for every selected wake to materialize, then commits an
`AgentInferenceDispatchStarted.through` checkpoint. One trigger-ready
selected-branch occurrence makes the agent runnable, and the materialized prompt
opportunistically coalesces every already-admitted selected-branch wake at its
cut, including wakes whose own deadline is later. It acknowledges only message-fact and agent-message wakes
whose nodes are ancestors of its selected-branch watermark.

If provider and extension initialization instead settles with no available
models, the harness retires the same materialized selected-branch wakes plus any
pending replay activation without committing an inference checkpoint or creating
provider work. One Alert-purpose actionable provider-configuration failure covers
the coalesced activation for that agent. Off-branch wakes remain dormant and
owned; a later model publication permits new message activations and any
subsequently selected dormant wake to use ordinary dispatch.

Explicit navigation is allowed while activation is owed. If the selected branch
does not contain a wake node, that wake remains dormant, retains any live
admission ownership, and is not scanned into context or acknowledged. Reselecting
its branch restores its prior eligibility. A committed standalone compaction
takes over triggering for wakes through its `resume_through` watermark. Those
wakes retain admission ownership and can still join fresh input or an explicit
flush until a checkpoint acknowledges them. Endpoint/session lifecycle cleanup, or the
settled-empty provider failure above, may retire the runtime wake.

The same branch ownership applies to committed activations parked behind
interception or context-readiness gates. Each obligation retains its captured
pre-activation cut and activation watermark. Only an obligation whose watermark
is an ancestor of the selected head may claim a checkpoint or compaction start.
Comparable selected-branch cuts choose the ancestor; sibling obligations remain
distinct and dormant rather than collapsing to a root cut or a CID-only token.
A successor transfers those obligations only after its durable commit. A delayed
successor that no longer belongs to the selected branch is rejected before
persistence and releases its runtime reservation without consuming the
obligation.

Compaction chooses a closed provider prefix and never separates a tool-calling
assistant from its result aggregate. A deferred message materializes after the
aggregate and cannot be consumed by a cut at the assistant. Activation-driven
compaction cuts before the earliest selected wake and carries `resume_through`
through the activation head. Continuation acknowledges only materialized wakes
covered on that branch. A failed successor cannot replace an owed watermark
with an ancestor or sibling. Facts accepted during standalone compaction remain
exact suffix content.

## Replay, recovery, and cleanup

Replay folds each canonical fact with the same sequence-aware placement and
rendering. Except for pending peer reviews, replay rebuilds one payload-free wake
for each uncovered activating typed receive or canonical `message.*` occurrence.
These wakes are immediately trigger-ready unless MAX advice or a covering
standalone compaction start makes them pull-only.
Pending peer reviews remain retained sources for explicit approval; replay does
not rerun main for them. Replay does not
recreate admission ownership, wait completion, watch fanout/edge, private reply
authority, or peer retry. A marked uncertain ordinary dispatch with deferred activating input is
superseded by durable `AgentPromptTerminated(Stale)` before that wake can run;
Tau never resends the uncertain prompt. Without deferred activating input, the
existing uncertain block remains.

Completed-worker recovery derives outstanding/answered message work from typed
received occurrence nodes, selected-branch checkpoint coverage, and a later
terminal non-tool response. It does not match generated wrapper text. A later
uncovered receive remains outstanding.

Checkpoint coverage and settled-empty selected-branch retirement release the
exact wake and peer byte weight. Endpoint termination/unload, pending-start
cancellation and final session shutdown clear applicable runtime wakes,
waits, watch isolation state, and admission weights; committed facts remain.
Stale-generation completions cannot install wakes after final session shutdown. If
this cleanup destructively cancels an already delivered interception request, the
responder follows the one-reply suspension contract in
[SPEC-tau-harness-event-processing](../crates/tau-harness/specs/SPEC-tau-harness-event-processing.md):
new publications bypass it until one stale reply is consumed, or disconnect
resets the connection.

No legacy journal is rewritten or heuristically deduplicated. Decodable old
`AgentPromptSubmitted`/`AgentPromptSteered` wrapper facts replay as recorded.
There is no migration, dual-read/write compatibility path, or body/message-ID
repair.

Cold replay applies the tree-global round and branch-applicability invariants
before any provider inference. A journal containing simultaneous open foreground
rounds fails closed; Tau does not infer ownership from branch selection, add a
compatibility schema, or repair the history heuristically. Cold recovery
terminalizes the sole open round even when its assistant is dormant on a sibling
branch, after which the existing node-producing result event may advance the
durable head.

## Routing, ACKs, and failure boundaries

Same-session sender and recipient publications remain separate and
nontransactional. Same-session `message` success means harness acceptance and
enqueue, not recipient provider work; a crash may leave sender projection/tool
result without the recipient projection. No automatic model-level ACK is
introduced. Cross-harness callback-bound typed authority and bounded admission
remain unchanged.

The target ACK becomes eligible after the exact receive occurrence completes
bounded persistence admission and its authoritative in-memory fold. It does not
wait for worker filesystem I/O, so an ACK or provider effect can survive a crash
that loses the journal fact. This boundary is governed by
[SPEC-semantic-journal-writeback-durability](SPEC-semantic-journal-writeback-durability.md).
The target's same-loop post-commit reaction queues or transfers the live wake
before sending that ACK, but model inference and response are not ACK
prerequisites. Only a confirmed target ACK permits the sender projection.
Target commit followed by ACK loss remains ambiguous: a retry may create a
second occurrence, wake, agent, model turn, and spend. Sender append failure
never rolls back the target. Tau adds no restart deduplication, distributed WAL,
or cross-journal transaction.

Peer count/body admission covers parked precommit receives and loaded or
pending-start uncheckpointed peer wakes. Commit transfers byte weight exactly
once from the pending continuation to the wake. Checkpoint or lifecycle cleanup
releases it exactly once. Restart drops runtime admission state with the wake.
