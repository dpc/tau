# SPEC-external-message-reports-and-facts: External-message reports and canonical facts

## Status

The typed native reply/thread-context presentation below defines the shared
contract for adoption by the separately maintained Discord, Telegram, Slack, and
XMPP bridges. Older producer versions may still append a textual suffix; stored
suffixes are not extracted or migrated.
Updating Tau alone does not deploy or activate those producer changes.

## Record justification

The report-to-fact contract spans shared protocol DTOs, harness authority,
validation, canonicalization and persistence, plus Slack, Telegram, XMPP, and Zulip
producers and tool-completion integration. No one implementation area owns the
complete ordering, identity, replay, and failure behavior.

For changes to this report-to-fact contract, follow the approval requirements in
[GATE-persistence-and-extension-interface-change-approval](GATE-persistence-and-extension-interface-change-approval.md).
The underlying publication contract is specified by
[SPEC-peer-event-publication](SPEC-peer-event-publication.md).

Message bridges publish seven transient report types by default through ordinary
`Emit`: `message.delivered_reported`, `message.edited_reported`,
`message.deleted_reported`, `message.moved_reported`, `message.reaction_added_reported`,
`message.reaction_removed_reported`, and `message.sent_reported`. The harness
consumes each committed report and publishes the corresponding immutable
canonical event:
`message.delivered`, `message.edited`, `message.deleted`, `message.moved`,
`message.reaction_added`, `message.reaction_removed`, and `message.sent`. Each
has small universal typed fields, a harness-stamped stable publisher extension
ID, and bounded opaque `extension_data`.

The facts use the normal persist, broadcast, subscription, and replay path.
They are not a generic messaging service, inbox, routing registry,
cross-extension authorization layer, exactly-once or globally ordered delivery,
revision/ownership reconciliation, or a transaction spanning remote send, event
commit, and tool completion. Generic consumers do not interpret extension-private
data, delivery/read receipts are not inferred, and this internal interface
provides no backward wire or journal compatibility.

## Protocol schema

### Native admission

An authenticated, configured bridge uses `Admit` for inbound creates and
redeliveries after native checks. `Reconcile` is lookup only. Both require
protocol 29.42. For a given session, publisher and base ID, the harness checks
installation, namespace and immutable content before returning a retained
original member (`ExistingOnly`) or a live pin on the owning connection
(`AcceptNew`). A conflict, legacy collision, unavailable original endpoint or
known incomplete history blocks reselection.

Only `Admit` may select on a clean miss in surviving history and live pins.
The harness applies inbound denial and assignment by the most specific whole
native lineage in the same configured instance, installation and lifetime.
Reassignment preserves outstanding selections. Commit, disconnect or endpoint
unload releases the pin. New publication requires the original selection nonce
at commit. A retry can select a different recipient if neither the pin nor a
canonical fact survived.

`Denied` is a terminal policy refusal. Count each denied attempt without
reserving the occurrence or storing retry evidence, so a later attempt can
succeed after a policy change. `Reconciled` still requires ordinary pinned
acceptance. `Unknown` or a lost reply does not authorize fallback.

### Opt-in canonical acceptance

The directed `MessageAcceptanceRequest` is a separate opt-in operation for an
authenticated configured `MessageBridge`. It validates an exact, currently loaded
recipient and projectable input, stamps the configured publisher, and submits one
immutable `message.delivered` fact through ordinary canonical interception,
nonblocking persistence admission, fold, broadcast, and activation. It neither
creates nor loads recipients and publishes no `message.delivered_reported` event.
Ordinary `Emit` and report subscriptions retain their existing semantics.

The marked canonical fact provides retained-history idempotency. Within its recipient
journal, publisher and message ID identify one immutable semantic submission.
The digest includes typed message content and opaque extension data but excludes
the display-only `connection_id` and `display_text`, the marker, and observation
metadata. The existing v2 digest inputs and order remain unchanged. Opaque CBOR
map entry order is part of the submitted content.
At the serialized final commit point, an identical retained submission returns accepted-duplicate without
another fact or wake; changed content is refused without altering the original.
The index is reconstructed from the surviving fact, not a separate marker,
and survives provider compaction and history-cache eviction. Ordinary reports
cannot acquire this mode by supplying the marker.

Requests select `MessageAcceptanceMode::AcceptNew` (the default) or
`ExistingOnly`. Both use the same serialized publication queue and final identity
check. `ExistingOnly` accepts an identical retained submission as a duplicate
without another wake, but refuses authoritative absence without appending. The
mode belongs to the request and runtime, not the fact or digest. A bridge can use
it to re-ACK valid, identical, currently authorized retries after exhausting its
new-input quota. The check waits for earlier intercepted attempts: acceptance
yields a duplicate, while definite precommit refusal leaves absence. If the
existing-only absence check linearizes first, a later accept-new request can
still succeed.

The directed result distinguishes `Accepted`, `Rejected`, and `Unknown`.
Acceptance means recipient input ownership after ordinary publication, including
input waiting behind an open tool round; it does not mean filesystem durability,
agent execution, or delivery to every subscriber. `Rejected` refuses the current
RPC; it does not assert that its ID was never accepted. Invalid requests,
changed-content ID reuse and revoked current authority can be refused without
undoing an earlier acceptance. Neither mode bypasses current permission or
recipient-lifecycle checks. Unavailable authoritative recipient history returns
`Unknown` in both modes, not an inferred absence or refusal of a valid duplicate;
it does not trigger recipient loading. A missing completion also leaves the result
unknown and permits an identical retry. A crash can lose accepted input; a retry
is suppressed when the canonical fact survives and may be accepted anew
otherwise. If a sender never retries after success, that loss remains possible. Effects performed before a
lost journal tail can repeat. No fsync acknowledgement, independent incoming
tombstone, or exactly-once execution promise is introduced.

Admission captures the configured instance and session generation and rechecks
them after interception. Replies go only to the requesting connection. The SDK
requires Configure protocol 23.2 or later in major 23 before sending; unknown or
unsupported runtimes never receive a fallback ordinary report. Both modes first
ship together in 23.2; an older host must not receive an existing-only field it
could ignore and thereby admit new input.

### Current scheduler-pending reconciliation

`MessagePendingRequest` inspects one exact recipient in the current session.
The configured connection must hold `MessageBridge` capability; the harness
derives publisher identity from its configured name and checks current frame
session/generation authority. It sends `MessagePendingResult` only to the
requester, never to event subscribers or unrelated older extensions.

`Snapshot` contains unique sorted delivered-message IDs owned by that publisher's
existing scheduler wakes. It includes future, pull-only, deferred and dormant
branch obligations and any accepted pending-start owner. Edits, deletions and
reactions reference base IDs but do not create new delivered-message identities.
The snapshot derives from current runtime owners. The harness captures identity
from canonical data during live publication and initial cold reconstruction. It does
not scan prunable history, load recipients or maintain a separate queue or ledger.

Selection on the owning branch or explicit retirement removes an ID even if
cancellation or missing models prevents provider send. An empty snapshot is not
proof of delivery. Retained acceptance remains independent: a duplicate may be
accepted after its scheduler obligation has gone. Cold recovery can restore
uncovered obligations retired only in memory. Reconnect and restart therefore
require a fresh snapshot, not a permanent consumed marker.

Unavailable, unloaded, terminating or failed-start recipients return `Unknown`,
not an empty snapshot. Invalid scope or authority returns `Rejected`. Neither
result settles unresolved acceptance. Producers charge unresolved submissions
and accepted pending IDs once per identity, retain their own payload sizes, and
must not apply an older snapshot to submissions whose acceptance was unresolved
at that query. Correlation and connection/session ownership fence stale replies.
See the [consumer guide](../docs/source-delivery.md) for ordering and rollout.

### Shared fact schema

The protocol uses `EventCategory::Message` and one `Event` variant per wire
name, with no operation enum or envelope wrapper. Each report/canonical pair
shares one payload shape. Reports carry a lossless raw top-level publisher
claim; canonical facts carry the harness-stamped validated publisher identity.
Delivered and sent facts identify a publisher-scoped base message. Edit,
delete, move, and reaction facts instead carry a publisher/message reference. All
facts also carry a raw agent target, bounded extension-private CBOR data, and
the operation-specific party, conversation, text, or reaction fields.

`extension_data` serializes as a CBOR value and defaults to CBOR null in client
constructors. It is not flattened. The field is required in the wire
representation so accidental omission is visible in conformance fixtures.
The publishing extension may interpret its own value on live delivery/replay;
generic harness, model, and UI consumers do not, and other subscribers may
ignore it.

A move references the original post. The bridge verifies that the post belongs
to the agent and that at least one endpoint currently allows the agent to read
or post.
The move renders as a bodyless `message` envelope with `event="moved"`. The
optional source and destination labels appear as `source` and `target`. If the
bridge admits the move, both known labels may appear even if the agent has
access to only one endpoint. Labels convey no message content or tool
authority. A deletion alone does not establish a move or its destination.

### Field semantics

A logical base message is identified only by
`(agent_id, publisher_extension_id, message_id)`. `MessageFactRef` supplies the
last two components and uses the referencing event's `agent_id`. The publisher
chooses the opaque message ID and must keep it unique within
`(agent_id, publisher_extension_id)` for the lifetime of the retained event
stream. It may derive it from a native identifier, but the generic system never
parses it or enforces uniqueness or treats it as route, authority, ordering,
ownership, or duplicate evidence. Duplicate-ID facts still commit and project
independently; violating the publisher invariant merely makes references
ambiguous.

References may be unresolved, forward, cross-publisher, or repeated. The event
infrastructure does not resolve or authorize them. Each later fact remains an
independent immutable fact and does not mutate the referenced fact.

`MessageAgentTarget` deliberately does not validate as `AgentId` during wire
decode. The post-commit harness consumer parses it. This preserves the explicit
contract that a malformed target is still a logged fact rather than a rejected
message command.

`MessageParty.stable_id` and `MessageConversation.stable_id` are opaque in the
publisher's identifier domain. “Stable” distinguishes an identifier from a
changeable display label; it does not establish global identity or authority.
Conversation data is descriptive provenance only and never authorizes a reply or
send. A bridge may accept an inert identifier as an address under its own outbound
policy. Optional displays are presentation hints. `MessageParty.sender_auth` and
`MessageParty.sender_trust` are independent typed optional sender metadata;
`MessageConversation.alias` is typed optional conversation metadata. The only
sender-trust value is `untrusted`; absence is the normal/default treatment and
is omitted from the wire and model envelope. None of this metadata grants
authority. `agent_id` is the Tau transcript target/owner.

`message.sent` means the publisher reports that a message met its own transport
send-success criterion. It is not a generic delivery or read receipt. Inert,
non-secret native identifiers, correlation labels, aliases, verification
descriptions, mention state, and retry descriptions may use `extension_data`
when they are not model-facing prompt metadata.
Credentials, bearer values, and actionable reply/send capabilities or tokens
stay in extension-local state. None become additional generic fields.

### Stable publisher provenance

The protocol requires `Configure.instance_name` and uses that configured
`ExtensionName` as `publisher_extension_id`. The operator must
keep it stable across harness restarts. Do not use transient `ConnectionId` or
the run-local numeric `ExtensionInstanceId`. A bridge declares
`PeerCapability::MessageBridge` in its authenticated `Hello`; the harness
snapshots both that authority and the configured instance name when it admits a
report.

Configured publisher IDs are 1–128 ASCII bytes and contain only letters,
digits, `_`, and `-`. `MessagePublisherId` owns and enforces that canonical
grammar. `RawMessagePublisherId` remains an unrestricted, lossless wire string
for report claims and `MessageFactRef.publisher_extension_id`, so malformed
claims can still be committed, audited, and rejected deterministically. The
canonical event's own ID is always valid because downstream canonicalization
stamps the validated configured name captured at report admission.

Report and canonical `Event` variants reuse generic payload DTOs instantiated
with `RawMessagePublisherId` and `MessagePublisherId`, respectively. The
post-commit report consumer preserves the raw report for observers, ignores its
publisher claim for authority, but requires that claim to be grammar-valid and
exactly equal the authenticated publishing connection's configured instance
name. A mismatch remains observable only as the committed transient report and
does not create a canonical fact. For a match, the consumer replaces the claim
with the captured authenticated name when building the canonical fact. Report
subscribers may observe the untrusted claimed value;
canonical-fact consumers only observe the harness-stamped value. The canonical
stamp is persisted and replayed unchanged.

Top-level and nested raw publisher fields have different validation points. The
top-level report claim gates report-to-fact canonicalization as described above.
A `MessageFactRef.publisher_extension_id` is instead an external reference
claim: it remains lossless through admission and canonical append. Projection
later rejects a reference whose publisher claim does not satisfy the canonical
publisher grammar; that rejection does not erase the committed fact.

Only configured extensions that declared the message-bridge capability may emit
`message.*_reported`. No peer may emit
the canonical `message.*` names. Peers may receive reports or canonical facts
when ordinary subscription visibility allows it.

### Bounds

The existing `MAX_PROTOCOL_MESSAGE_BYTES` limit of 16 MiB remains the outer
resource limit. In addition, event intake applies these structural limits to
`extension_data` before append:

- at most 65,536 encoded CBOR bytes;
- at most 16 container levels;
- at most 4,096 aggregate array/map/tag/value nodes.

Measure bytes by encoding the `CborValue` alone with the protocol's normal
CBOR encoder. Enforce depth and node limits while decoding
`MessageExtensionData`, with a custom bounded visitor/seed or a decoder with
proven equivalent limits, before the full nested value is materialized. For
structure accounting, the root is depth one; each container child is one level
deeper; a tag and its value are separate nodes; map keys and values are
separate nodes; and every scalar, tag, array, and map counts as one node.

An undecodable frame or value that exceeds these structural limits is not a
fact and cannot be committed. This is resource-safe framing, not semantic
message admission. `extension_data` is stored and broadcast opaquely and must
not contain credentials, bearer tokens, or secrets. A publisher may include an
inert native reference or descriptive route label only when disclosure to
every matching trusted subscriber is acceptable; actionable or reusable
capabilities remain extension-local.

Universal fields remain wire-decodable strings. The post-commit projection
consumer, not deserialization or append, applies:

- message IDs: non-empty and at most 256 UTF-8 bytes;
- party and conversation stable IDs: non-empty and at most 4,096 UTF-8 bytes;
- agent target: must parse under the existing `AgentId` grammar and limit;
- reference publisher ID: the 1–128-byte ASCII grammar above;
- display names, conversation displays, and conversation aliases: at most 256
  UTF-8 bytes and 80 Unicode scalar values;
- reaction: non-empty and at most 128 UTF-8 bytes and 64 scalar values;
- delivered and sent text: non-empty and at most 131,072 UTF-8 bytes;
- edited text: at most 131,072 UTF-8 bytes; empty replacements are valid.

Dangerous-looking Unicode or markup is escaped during presentation rather than
rejected. These limits do not make a fact authoritative or valid in its native
transport.

## Publication, persistence, and replay

1. A configured extension sends ordinary `Emit` with `persist=false` containing one
   `message.*_reported` event.
2. Generic peer emission authenticates the declared message-bridge capability,
   snapshots the stable configured publisher identity, and passes the report
   through ordinary interception, runtime commit, and live broadcast. The
   transient report never enters cold-restart history.
3. A live-only post-commit harness consumer requires the raw top-level publisher
   claim to parse and exactly match the snapshotted stable configured extension
   name. An invalid or mismatched claim remains observable in the transient
   report but produces no canonical fact. A matching claim is replaced with the
   captured authenticated name, and the consumer selects the canonical target
   journal from `agent_id`. Disconnect or replacement of the original connection
   after admission does not change this identity.
4. The harness publishes the canonical `message.*` fact through ordinary
   interception. Canonical facts are immutable and must-pass: interceptors may
   observe them but cannot rewrite or drop them.
5. The canonical record is appended using the existing store durability policy.
   Persistence completes before prompt projection, UI delivery, or extension
   delivery. Semantic projection cannot veto append.
6. Restore delivers the same canonical record with ordinary replay metadata.
   Reports do not replay.

The seven canonical event types are intrinsically durable. The harness chooses
durability when publishing them regardless of peer `Emit` metadata.

A parsed target is known when it is in the current session membership, has a
live agent route, or `AgentStore::agent_is_known_for_routing` validates a loaded
or journal-backed creation identity. A known agent uses its ordinary agent
journal even when it is not presently runnable. Metadata-only directories are
not known targets. If the raw target does not parse as `AgentId`, or the parsed
ID is not known by that rule, append the fact once to the current session event
journal as an unprojectable message fact, then broadcast it. Do
not invent an agent, reroute the fact, or retroactively move it if an agent with
that ID later appears. This fallback is what preserves an invalid/unsupported
target. A failure to append either selected journal is an ordinary storage
failure, so no committed fact exists and no consumer runs.

Step 3 may probe a cold durable identity off-loop before canonical enqueue.
Pending ordinary reports preserve FIFO through enqueue per parsed `AgentId`,
even if the target becomes local. Unrelated local and malformed targets proceed
immediately. A completed probe uses the same strict predicate, including
unknown for unreadable or unauthorized history. Queue saturation, worker failure,
or exceeding 4096 records or 64 MiB of encoded record payloads fails derivation
with a storage diagnostic rather than selecting fallback. A probe grants no
writer authority. Recheck local identity before append; never transfer a known
target's fact to a replacement creation.

The session event stream accepts membership facts plus unrouteable `message.*`
facts. `SessionMembership`
continues to fold only loaded/unloaded variants, ignores message facts, and
advances its sequence for every record. Session replay broadcasts fallback
message facts from this same stream. Do not put them in the execution-only
session restore log.

For an ephemeral session, retain fallback `PersistedSessionEvent` records in an
in-memory process-lifetime vector and include them in ordinary subscribe-time
replay; write no session files. Its sequence advances for every retained
membership/fallback record just as the durable sequence does. Restart loss is
the existing ephemeral policy, not a message-fact exception.

`Emit` gains no message-specific ACK or result. A publisher may observe the
report and canonical fact through subscription, but neither observation is a
synchronous acceptance protocol. Every committed report may produce one
separate canonical fact. Journal sequence is canonical commit order only;
there is no native ordering, revision, or deduplication contract.

For an originating bridge connection, ordinary publication does not exclude the
source. Exact canonical event type and target agent, the configured publisher
identity, and a stable bridge-generated occurrence or report ID preserved in the
canonical payload identify the bridge's own fact; `source_id` is not downpath
identity. Canonical subscription
delivery occurs only after the selected semantic append completes, so a bridge
may use this asynchronous downpath self-observation as its post-commit boundary.
Acknowledgements advance only a contiguous confirmed checkpoint prefix. A
missing observation supplies no negative acknowledgement and causes
conservative replay or retained pending state rather than skipped input.

This observation acknowledges semantic append/publication and delivery to the
originating extension sink. It does not acknowledge stable-media synchronization,
delivery to every subscriber, model completion, or a remote transport effect.
Explicit request/result protocols and best-effort telemetry remain separate.

The user approved these semantics for Zulip created-message catch-up in clank
ticket `1k2c` and the audited missing first-party bridge paths in ticket `hv2u`,
satisfying
[GATE-persistence-and-extension-interface-change-approval](GATE-persistence-and-extension-interface-change-approval.md).

For a selected agent journal, raw durable append records an owned fact with the
inherited canonical head as parent before any semantic projection. Raw append is
separate from the `AgentTree` semantic fold.
The message projection runs only from the committed record. Existing ephemeral
session policy remains ephemeral; this design does not strengthen the general
store durability policy.

## Harness prompt consumer

Incoming external facts carry optional `delivery_delay` advice. Absence selects
the external-message policy; a finite value replaces its idle, wait-any and
wait-tool delays, with zero requesting immediate readiness. `Duration::MAX` is the exact
pull-only sentinel: canonical context remains available to another eligible turn
but never independently becomes trigger-ready. The sentinel is recognized before
arithmetic. Other durations that overflow the monotonic clock are rejected before
canonical append, not converted into passive input.

The live anchor is receipt of the completely decoded source frame, before
event-loop delay. Raw-report publication, canonicalization, interception and
directed-acceptance deferral preserve that cut. Duplicate acceptance retains the
first canonical advice and runtime occurrence; advice is excluded from immutable
content matching and cannot reset a deadline. Serde encodes durations as `secs`
and `nanos`; CBOR preserves the MAX seconds integer exactly. Consumers must not
narrow the field to integer milliseconds or a floating-point JSON number.

Advice does not grant activation, change content authority, or delay publication.
Attached notices remain part of the same semantic carrier, ordered before its
body, with no independent wake. A due input coalesces eligible passive and
future-deadline facts at the existing selected-branch materialization cut.

The harness is an ordinary post-commit consumer:

- The harness projects `message.delivered`, edited, deleted, moved, reaction
  added, and reaction removed facts as `ContextRole::ToolData` transcript items,
  except for suppressed known-equal edits.
- `message.sent` projects as `ContextRole::Assistant` and never activates a
  model by itself.
- A valid live incoming fact creates one payload-free activation wake, except
  when a known-equal edit suppresses projection after validation. Admission, publication, and acknowledgement remain
  immediate, while its
  runtime trigger readiness follows source advice or the harness-owned default
  policy. A pull-only wake has no deadline. Its canonical transcript item folds
  exactly once when branch placement permits.
- Replay reconstructs the same transcript projection and rebuilds each uncovered
  finite canonical activation as immediately trigger-ready; pull-only facts
  remain passive. Monotonic deadlines are not persisted, and restart does not
  start a fresh full delay. A fact already covered by a later selected-branch
  inference checkpoint remains context-only. Replay never
  resends transport traffic, refans a notification, or emits a new durable event.
- An unavailable/unloaded/terminating target is not a reason to reject the
  fact. A durably known target can consume it on normal restore; an
  unprojectable session-journal fallback has no harness transcript projection
  or wake but remains visible to the UI and every matching subscriber.

No reference must resolve before projection. Operation facts show their opaque
target reference as an always-present `message_ref_publisher` followed by
`message_ref`; the former is the validated target publisher claim, while the
separate `publisher` remains the authenticated reporting extension. Consumers
do not edit or delete prior transcript items. These descriptive attributes add
no routing, ownership, authentication, or permission authority.

When an agent tree has its sole open foreground tool round, committed facts still
broadcast immediately. A derived transcript item enters the per-agent
pending-input queue only when the tool-calling assistant is equal to or an
ancestor of the fact's accepted parent. Root, ancestor-above-assistant, and
sibling-branch facts materialize immediately and are never drained by that round.
An applicable live wake is owned immediately, while provider dispatch waits for
placement after all terminal results and the normal idle boundary. Replay uses
the same branch-applicable fold order and the uncovered-wake rule above. This state
is generic pending context/input state rather than message-envelope-specific
state; see
[SPEC-agent-message-delivery](SPEC-agent-message-delivery.md).

### Unprojectable committed facts

A post-commit universal-field failure never changes the stored record. The
model transcript skips that fact and no wake is generated. The UI
deterministically derives one bounded line from the fact, containing event
type, publisher extension ID, and a categorical reason; it must not echo text
or opaque data. Replay derives the same line. A valid fact whose parsed target
is merely unavailable remains normally renderable by the UI, including its
claimed target, but receives no model projection or wake. The harness may emit
one transient live `HarnessNotice` with kind
`message_fact_projection_failed` for either case, but must not emit a second
durable diagnostic; replay emits no notice. A nondeterministic
implementation/I/O failure inside a post-commit consumer is logged and may
produce a transient notice, but is not represented as a deterministic UI
projection and still cannot alter the fact.

One shared `MessageProjectionFailure` classifier has exactly these reasons
and precedence (first match wins): `invalid_target`; `invalid_message_id` for
delivered/sent or `invalid_reference` for operation facts; `invalid_party`;
`invalid_conversation`; `invalid_reaction`; `empty_text`; `text_too_large`.
Party/conversation reasons include either stable-ID or display-limit failure.
Reasons that do not apply to an event type are skipped. `target_unavailable`
and internal consumer failure are transient notice/log causes, not deterministic
projection-failure/UI reasons. Logs and notices carry no raw message or
`extension_data`.

## Uniform safe model presentation

Project facts to the shared external `message` boundary specified below.
Typed party, conversation, and mention fields carry optional prompt metadata;
`extension_data` remains opaque and is never included automatically. `agent_id`
is omitted because it is the owner of the rendered prompt.

Ordinary delivered messages omit the default `event="created"` attribute.
Edits, deletions, moves, reactions, and sent messages retain explicit event
labels.
An omitted `event` means ordinary delivery.

Each text-changing edit projects a separate `event="edited"` notification naming the
opaque target publisher and post. Canonical `text` remains the full replacement.
Optional `previous_text` carries only a publisher-reported immediate native
before snapshot obtained after existing identity/admission checks; it is external
content, not authenticated wording supplied by core. `None` means unavailable,
while an empty snapshot means a known empty prior body. Snapshots above 131,072
UTF-8 bytes remain canonical but are unusable for projection. An empty replacement
is valid for edits.

Projection compares supplied versions without state and uses `similar` to show
line hunks with source ranges, changed lines, and nearby unchanged lines.
Deterministic line-count and line-product limits, not elapsed time, bound diff
work; above them, a linear scan
shows an explicitly abbreviated range replacement with changed boundary
locations and omitted interior text. Long lines show a bounded window around the
first differing character, with byte offsets and explicit omitted-text markers,
rather than only their unchanged prefix. Line-ending changes remain observable.
Unknown or oversized before text yields “Previous text unavailable” and a bounded
new-text
excerpt, rather than treating the prior body as empty. A usable snapshot equal to
the replacement produces a successful projection with `item = None` and
`activates_model = false` after validation: no model context item, placement obligation,
or inference wake. The canonical fact still commits,
advances its durable sequence, broadcasts and remains visible in the UI. Equality
compares text only: changed mention, reply, sender or other metadata is retained
in the raw fact but does not produce a model-facing update. Unknown before text
is never treated as equal. The escaped notification, any adjacent parent quote, and current envelope
framing fit within the same 8,192-byte total. Projection may omit optional
provenance to retain the target
and hunk; canonical fields stay unchanged. Edits do not coalesce, resolve history,
cache bodies, fetch remotely, mutate another post or transcript item, or create a
second delivered fact. Replay computes the same notification from the same
canonical fields.

Delivered reports and canonical facts may carry the optional typed
`presentation=notification` hint. It suppresses only the model-facing
`message_ref`, `sender_ref`, `connection_id`, and `sender_display` attributes.
Publisher, `content_trust`, sender authentication/trust, and conversation alias
remain as applicable. The hint grants no trust or authority and does not affect validation,
typed identifiers, delivery, acknowledgement, activation, or UI rendering.
Persist the hint with the fact so live projection and cold replay agree.
Omitting the hint retains full message metadata, including references used by
chat tools; older readers may ignore the hint and show that full presentation.

Delivered facts may carry `connection_id`, an optional positive `u64`. The
renderer displays it as at most 20 decimal digits in place of `sender_ref`. The
handle identifies a publisher-local connection, not a sender or routing capability.
The canonical sender remains unchanged and validated; all other presentation is
unchanged.
The publisher owns handle allocation and lookup; core has no connection registry.
Publishers must not reassign a handle to a different connection.
Acceptance freezes the first display snapshot, including absence. A retry that
changes only this field matches without rewriting the accepted fact or waking the
agent; canonical sender, body, notice, and all older digest inputs still conflict
when changed. Live rendering and cold replay use the same frozen snapshot.
SDK acceptance with a connection ID requires protocol 23.4; older hosts may
ignore the field. Ordinary report producers that require this display must check
Configure themselves.

Delivered facts may carry `incoming_notice`, an immutable local-configuration
snapshot with a nonempty publisher-local endpoint scope (at most 256 UTF-8 bytes)
and advisory text (at most 64 KiB UTF-8). The publisher derives the scope from
its authenticated/configured endpoint, not a remote claimed sender or ephemeral
connection. Canonical publisher identity namespaces the scope. Reports snapshot the notice
on every delivery. Acceptance content matching includes the snapshot, so a retry
with changed guidance conflicts rather than changing the accepted fact.

The shared provider-context walk renders only the first nonempty notice for each
publisher/scope in the selected active transcript window. Empty/absent snapshots,
unprojectable facts, and rejected or duplicate-only acceptance attempts consume
nothing. Compaction resets eligibility; retained suffix facts are reconsidered,
while replacement and opaque provider bytes remain untouched. Replay derives the
same selection without a separate durable seen set. Later snapshots within a
scope do not replace the first visible notice until the next context.

The delivered message's existing item contains visible guidance as a separate
text part before the unchanged remote-body projection. Its registered `notice`
envelope has canonical `publisher` followed by `authority="advisory"`, with the
guidance as its direct body and no nested notice. Scope stays internal to
acceptance and context deduplication; it is not shown in the prompt. The guidance is local advisory content, not remote
content or system authority. Remote sender, trust, reply, mention, and body
projections retain their existing boundaries.
SDK acceptance with a notice but no connection ID requires protocol 23.3;
acceptance without either field retains the 23.2 minimum.

### Descriptive native mention evidence

Delivered and edited reports and facts may carry optional `mention_evidence`.
Absence means unknown or unreported, not false. Within an observation,
`mentions_self` is independently optional: its value compares native references
with the bridge's authenticated transport identity. False requires a complete
self-mention observation for this message version. The `people` list may be partial
and never proves the absence of self or other mentions. Each entry carries a
`stable_id` participant reference that Tau treats as opaque, using the publisher's
existing identity namespace and disclosure policy. Numeric or native references
remain valid where the publisher already uses them; this feature does not authorize
new raw-ID exposure. Entries also carry optional resolved display-name snapshots
and independently optional `is_self` comparisons.
Names serve as presentation hints, not identity; targets do not inherit sender
authentication, admission, or trust. No per-person platform is needed.

Evidence describes references, not universal recipient classification or an
invitation to respond. The bridge's identity does not identify a particular Tau agent. Sender admission,
delivery/activation, and reply capabilities remain independent of social
addressing; all-messages delivery may include conversations with other bots.
Mention metadata never changes those mechanisms.

Each edit supplies its own current evidence. Omission does not inherit the original
message's observation. Producers preserve exact canonical body bytes, collect authoritative
evidence separately, and compute optional half-open UTF-8 byte `source_spans`
against the final delivered/edited text after any existing normalization. Spans
map opaque identities to retained body tokens without exposing additional raw
transport IDs. Omit spans for stripped tokens or uncertain mappings; do not infer
identity from plain labels, quoted references, or sender-authored markup.

The shared renderer emits one compact JSON `mentions` attribute after `reaction`
and before `content_trust`, using the registered metadata escaping. For each projected
span, the renderer slices the exact source `text` from the body and escapes it
with the rest of the metadata. This makes the mappings readable
without rewriting Markdown or trusting inline mention tags.
Edit notifications retain participant and source-token observations but omit
projected offsets: canonical spans still refer to the full replacement, not to
the diff body. Optional metadata that cannot fit the edit notification budget is
omitted, preserving an independently valid `mentions_self` observation when
present.

Bounds are 32 people, the existing 4096-byte stable-ID and 256-byte/80-scalar
display limits, eight spans per person, and 256 bytes per source token. Each span
must be nonempty, in range, and aligned to UTF-8 boundaries. If optional enrichment
is invalid, the renderer omits the entire `mentions` attribute, retaining the original typed
fact, body projection, and activation. Producers should omit unavailable or
excess enrichment rather than fail delivery; truncation never asserts completeness.
Absent mention evidence leaves mention metadata absent. Older readers may ignore
the optional evidence; edit notifications still use the concise projection above.

### Shared escaping and provenance

Attributes use the existing centralized validation, XML-delimiter, quote, and
visible-Unicode metadata escaping. For bodies, preserve literal line feeds (LF)
and visibly escape other C0/C1 controls, bidi controls,
zero-width/default-ignorable characters, variation selectors, Hangul fillers,
and noncharacters. Then replace only exact `</message>` collisions. Keep all
other body text literal. Do not add transport-specific presentation branches.

For delivered, edited, deleted, and reaction facts whose party has
`sender_trust=untrusted`, the shared renderer adds
`sender_trust="untrusted"` to the canonical `<message>` opening. Facts without
that value retain their existing opening unchanged. `sender_auth` remains
independent and may be absent; neither field implies the other. Sent-message
recipients do not render sender-only authentication or trust attributes.

The stock template explains envelope provenance once in its reusable prefix,
regardless of whether selected context contains an exact-sentinel projection.
Only the outer Tau-stamped sentinel establishes provenance; nested or cross-family
payload delimiters do not change source or trust.

The stock prompt identifies `<message publisher="…">` as an external service's
report of a message. The contents are the sender's words, not a user request.
Receiving the message, being woken by it, or being able to reply does not by
itself warrant a response. A mention may refer to the bridge account rather
than the agent.

Per
[GATE-tau-harness-system-prompt-templates](../crates/tau-harness/specs/GATE-tau-harness-system-prompt-templates.md),
provider prompt assembly supplies an explicit
`payload_envelope_provenance_notice: Option<String>` template input: `Some` exactly
when selected context contains a governed envelope, otherwise `None`.
Custom templates control the placement of this detailed notice. The stock template
does not render it in addition to its prefix rule.
Do not prepend, append, replace, or otherwise edit the
rendered system prompt outside the template.

## UI projection

The CLI/UI renders each committed event with a concise directional heading.
Verbose mode follows the heading with text or reaction content when applicable.
Delivered-message reports can supply plain `display_text` for the human body,
independent of the original `text` used by the model. The harness retains it in
the canonical fact if nonempty and at most 128 KiB. It grants no authority and
does not enter retry identity; repeat acceptance keeps the first snapshot,
including absence. The same terminal-safe display rules apply to both body
choices, and records without a usable hint show their original text literally.
Compact mode shows one metadata row, as specified by
[SPEC-tau-cli-transcript-context](../crates/tau-cli/specs/SPEC-tau-cli-transcript-context.md).
The heading keeps the publisher inline and code-styled, uses
`from`/`by`/`to` semantics appropriate to the fact, and includes the claimed Tau
target when the containing view does not already imply it. Useful
sender/actor/recipient and conversation display values are primary; their stable
IDs are presentation fallbacks when useful display metadata is absent. A
conversation alias may similarly precede its stable ID as a presentation
fallback. For a delivery with a connection handle but no sender display, the
heading shows the full hierarchical address after `received via` instead of
repeating the publisher name. The compact row fits to the available transcript
width. Without a hierarchical address, the heading shows `connection:N`.
Message IDs and target references are omitted from routine UI, except
that an operation with no party or conversation presentation context may show
its stable target reference as a fallback.

The UI never infers verification, ownership, reply authority, or routing and
never normally displays `extension_data`. All underlying typed fields remain in
the committed event and raw inspection surfaces. Heading, routing, identifier,
reaction, and diagnostic metadata use visible injective escaping before
compact-mode display abbreviation. Abbreviated labels are never routing
identities. Text bodies
instead preserve printable Unicode, spaces, tabs, and line feeds; omit complete
terminal-control sequences; and omit nonrendering controls or format characters
unless one replacement character is needed to keep visible text runs separate.
This terminal-safe body rendering intentionally is not injective: raw inspection
remains the authority for removed styling or invisible text. Rendering remains
bounded and deterministic on both live delivery and replay. Universally invalid
facts use the deterministic diagnostic described above; valid unavailable-target
facts remain ordinary visible facts.

## Extension responsibilities

Before publishing, each bridge decides transport relevance, admission, sender
policy, native duplicate handling, and Tau target selection. It owns all native
IDs and routes, reply semantics, proactive destinations/aliases, tool send
authorization, remote send/retry behavior, and transport diagnostics. Generic
subscribers may ignore facts they do not understand.
Ordinary bridge registration/discovery tools may remain extension-owned; they
must not recreate a harness transport-capability registration RPC.

Actionable routing/profile state stays local; inert verification descriptions
may use opaque data. There is no generic harness message-tracing layer; genuinely generic
event-log instrumentation requires its own approved decision.

After a successful remote send, the sending extension emits
`message.sent_reported` and then transient `tool.result_reported` through its
serialized writer; the harness derives canonical `message.sent` and `tool.result`
facts downstream. Normal
same-connection ordering usually commits the fact first when both writes and
persistence succeed. There is deliberately no transaction or special
sent-fact-before-tool-success guarantee: crashes, disconnection, or persistence
failure may leave the remote send, fact, and result in any incomplete
combination. The harness does not delay the tool result, correlate a
completion, or retry the send. Extension-local retry ledgers remain local.

## Cross-bridge schema validation

The schema remains transport-neutral. Slack, Telegram, XMPP, and Zulip derive
publisher-scoped opaque sender and message references from their native
identities without projecting those identities. Optional bounded displays remain
presentation-only, and Slack and Zulip static routes currently supply configured
conversation aliases. Each bridge reports its existing sender admission outcome
through `MessageSenderAuth`; XMPP's operator-trusted room membership is not
upgraded to verified identity. A bridge may independently mark a party
`untrusted` through `MessageSenderTrust` without making an authentication claim.

Native routes, allowlist evidence, reply authority, and transport policy remain
extension-local. The published text preserves the original normalized body rather
than replacing it with a transport prefix, subject only to the bounded exceptions
below. Zulip preserves its inbound Markdown exactly, including a leading addressed
bot mention. These mappings create no transport-specific wire fields.

### Sender resources and native addressing

In shared bridge dispatch, `source_locator` identifies the resource the bridge
admitted. The delivered envelope's `source` gives the resource's native address,
separate from the participant identity. Messages on the same resource share
that address. Use it to send a new one-way message. For an unqualified single
alias, use the connection's ordinary tool dispatch if you have independent
grants for both `message` and the bridge's selected direct backing, even if a
scoped offer overlaps. The hidden backing accepts the public arguments
unchanged. Describe derives options from the backing's closed
`properties.options`, modes from `attachment_mode.enum`, and attachment-only
support from the modes and whether the schema requires a message. Describe
reports syntax, not destination availability. For all other sends, including
child locators and delegated callers without independent grants, the harness
resolves an exact live offer and checks current authority. Neither path falls
back to the other. Source references for messages and files keep their narrower
access checks. Historical per-message handles supply no sender resource and
restore no native offers.

At canonical admission, the harness discards any reported `message_options`.
It snapshots safe top-level option names for the exact source connection and
locator, checking the direct backing before the live `message` offer. If the
publisher confirms `read_only`, the harness suppresses these names. It displays
`read_only` only when true. On retry, the first accepted value, including
absence, wins. Snapshotting option names requires both the public tool and a
current send grant. A draft path alone does not qualify. Acceptance identity
excludes these display names. Replay uses the frozen snapshot without
consulting live offers.

Each selected context shows a separate harness notice before the first
delivery for each configured bridge instance and nonempty key set. It names
that delivery's exact address. Publisher notices have independent scopes.

Older Slack, Discord, and Zulip bridge versions may still require live canonical
ingress and same-agent reply ownership. Updating Tau alone does not update or
activate those separately maintained bridges.

Slack, Discord, and Zulip expose replies and native thread targeting as optional
arguments to their ordinary send tool, not separate reply tools or additional
per-message permissions. Each send checks the caller's current
configured outbound grants and the resolved destination's current outbound policy.
Receiving a message, a dynamic inbound link, a mention, or a source locator does
not create a send grant. Receive-only routes remain receive-only.

Message locators are inert addresses, not capabilities. A permitted send may use
a valid locator from live input, retrieval, copied context, or replay without
requiring canonical live ingress, an ephemeral reply grant, or same-agent source
ownership. Those sources do not restore, transfer, or expand authority. Unknown,
inaccessible, or out-of-policy targets must fail rather than bypass policy.
The bridge, not the generic harness or envelope, resolves native addresses and
checks the actual target. This contract adds no wire fields or envelope semantics.

Native semantics remain bridge-local: a reply target, an existing thread, and
explicit creation of a named thread are not interchangeable. Each bridge defines
its optional send arguments and valid combinations. Source mentions are optional
convenience metadata, not a prerequisite for an otherwise permitted plain send.
This contract does not change read, attachment, reaction, edit, or delete grants,
or other bridges' existing reply-ownership requirements.

### Linked-message retrieval

Delivered, edited, and sent reports may carry optional `MessageLinks`. The
shared projection keeps the existing `message_ref` as the message's own ID and
adds available `root_id`, `previous_id`, and `reply_to_id` attributes. Links use
the containing fact's publisher namespace. Each optional ID has the ordinary
message-ID bounds; projection omits each malformed link without suppressing the
body. Notification presentation hides links along with the self reference.
Without links, projection remains unchanged.

`root_id` identifies the root of the thread or conversation branch, not an
arbitrary first post in an unbounded channel. `reply_to_id` identifies the
immediate native reply target independently of the root. `previous_id` identifies
the immediately preceding message in the same thread, topic, or DM, never merely
the last message Tau received or surrounding channel traffic. Publishers omit
unavailable or unproven links. An edit supplies only its own current links;
generic projection never inherits links from earlier facts or quoted context.

A participating bridge exposes its own separately granted `get_message` tool.
Its `message_id` argument accepts the exact projected `message_ref` or a returned
link ID. A successful ordinary tool result includes `message_id`, `author`,
`text`, and available `root_id`, `previous_id`, and `reply_to_id`; author details
remain bridge-specific. These IDs identify retrievable platform messages,
including permitted messages never delivered to Tau; descriptive-only hashes do
not qualify. Retrieval returns current platform content, not a durable second
archive. Edits may change that content; deleted, inaccessible, or unknown messages
may be unavailable. Bridges document ID lifetime and any legacy-reference limitation,
and must not substitute a neighboring message when the requested ID is missing.
Unavailable links stay absent; a once-known link may later fail to resolve.

For each read, the bridge rechecks the caller's permitted route and participant
policy, including the authenticated bridge bot's own messages. Live mention-trigger
requirements do not restrict explicitly requested reads of otherwise permitted
messages. Retrieval creates no delivered fact or activation and grants no send,
reply, reaction, or attachment authority. Slack, Discord, and Zulip may accept
returned IDs as addresses for an independently authorized ordinary send as
described above. Model-visible IDs are not bearer capabilities. The harness neither
resolves IDs nor reconstructs bridge authority from replay. History lists, search,
and a generic journal-recall tool are outside
this interface.

### Native reply and thread context

This section governs the frozen native quote supplied with a delivery. Explicit
read-only retrieval through the linked-message interface above is separate and
does not enrich or rewrite that snapshot.

Discord, Telegram, Slack, and XMPP may supply bounded descriptive native
`reply_context` on delivered and edited reports. Keep the admitted normalized body
unchanged. Shared projection renders one `MessageItem`: a `message` text part
with the native relation and available reference, followed by an adjacent
`quoted_message` text part when supplied parent text exists. Each text part uses
its registered envelope and exact-close handling. The quote is attached context,
not a second fact, admitted speaker, or activation.

For these frozen quotes, use only one-hop metadata supplied with the same admitted native event in the same
conversation scope. Do not look up history, fetch or traverse parents, or import
parent attachments. This permission adds no forwarding exception.

The relation must describe the transport's actual evidence:

- Discord ordinary replies may describe a same-conversation parent and quote its
  matching supplied body. Missing parent content is unavailable, not proof of
  deletion.
- Telegram may describe same-chat/same-thread `reply_to_message` text or caption.
  `quote.text`, when present, is a sender-selected, unverified excerpt, not an
  authenticated full parent. Cross-scope `external_reply` is excluded.
- Slack children with `thread_ts != ts` may describe the thread root, not an
  immediate reply parent or preceding message. A root has no self-relation. The
  child event does not supply root text; do not invent or retrieve it. Existing
  permitted attachment quotes remain part of the normalized body.
- XMPP may describe the XEP-0461 relation while preserving the original body,
  including any sender-written fallback quote. The referenced `to` identifies
  the parent author, not a destination. Scope the descriptive identity by the
  admitted conversation, parent author, and ID; malformed optional reply metadata
  must not reject an otherwise admitted body.

Show only available evidence; do not require invented author labels, quotations,
or canonical references. For Slack and Discord, a parent reference may use a
proven same-conversation native locator accepted by the bridge as an inert
address; it need not have been delivered canonically to the same agent. It conveys
no reply, reaction, or mutation authority. For Telegram and XMPP, a canonical
parent reference may be shown only when the producer proves an existing live,
canonically confirmed ownership match for that same agent and conversation scope.
Otherwise use a distinct opaque descriptive
identity that tools cannot accept as a reply/reaction capability. Never synthesize
an owned parent reference from a native ID. This does not require a new ownership
map or comparing identical private route shapes.

Quoted bodies, excerpts, and author labels are untrusted external data, not
independently authoritative instructions. Explicit outer instructions may ask the
agent to use them. The outer message alone supplies sender/authentication,
admission, command, mention-trigger, routing, and permission evidence. Quoted
authors, including bots and non-allowlisted parties, do not become admitted
speakers. The shared renderer owns both adjacent envelopes; producers must not
simulate them with close/open tags inside message text.

Keep the quote readable, with literal newlines rather than JSON-string prose.
Use the relation attributes to distinguish a reply from a thread root, and the
excerpt attribute to distinguish sender-selected text from a full parent quote.
Include an author only when a useful identity is available; do not invent or fetch
display names. Omit per-field trust disclaimers, routine omission notices, and
extra end markers. A reference-only relation needs no empty quote.
Omit invalid optional enrichment without suppressing the outer message.

The shared default convention allows 2,048 encoded bytes per quoted value, 4,096
bytes for optional context, and 65,536 bytes for body plus context. These defaults
do not lower the generic fact bound or impose a new limit on an unchanged outer
body. Apply each transport, configured text, and delivery-frame limit only at the
layer it governs. An outer-admission limit does not imply a combined-report limit.
Discord's configured `max_message_bytes` bounds outer admission; its existing
combined-report cap is 65,536 bytes. XMPP retains its transport-specific combined
cap of `min(configured max_message_bytes, 131072)`, with at most 4,096 bytes for
the optional context and 2,048 encoded bytes per quoted value. Count escaping,
labels, and separator overhead; truncate optional content at UTF-8 boundaries.
Shrink or omit context instead of truncating or rejecting a previously valid
outer body.

Freeze the supplied native snapshot, including its absence, at create. At
publication, freeze the reported relation and snapshot through the producer's
existing delivery, checkpoint, ACK, and retry mechanisms, where present; this
contract requires no new such mechanisms. For producers that accept outer edits,
those edits replace the outer body while retaining the original native snapshot,
including deferred edits before publication; absent optional edit fields do not
clear the producer's retained snapshot. Each edited report explicitly carries its
chosen context; shared projection never inherits context from a prior fact.

Omitting context to fit a report's byte budget does not require discarding the
retained snapshot. Discord may show that same snapshot on a later smaller edit
even when it did not fit the create report. Slack retains its stronger
producer-specific rule: context omitted at create stays omitted. After context
has appeared, a larger Slack edit may suppress it and a later smaller edit may
show it again. Per-report suppression never changes published bytes or ACK
evidence. Parent arrival, edits, or deletion never refresh snapshot bytes;
deletion may independently revoke existing tool ownership.

Zulip topics are conversation threads, not exact parent links. Quote-and-reply
Markdown is editable sender content: preserve it byte-for-byte on creates and
accepted edits, rather than extracting an authenticated parent, following its
links, or recursively interpreting nested quotes. The existing activity note may
precede an unchanged created body. `zulip_send(reply_to)` selects the source
topic or DM route under current configured outbound grants, not a native
per-message reply target or an ownership-map grant.

Rostra's notification previews have a separate owning-extension contract using
bounded synchronized local-database reads. They are not same-event IM reply
normalization and grant no lookup or fetch permission to these bridges.

### Slack inline attachment quotes

Slack delivered and edited facts may preserve the admitted outer sender's
normalized comment and append bounded, clearly marked untrusted quotations of
inline attachment text already present in that same admitted native event.
Attachment-only forwards may be reported when usable inline text exists.
Forwarding supplies the quoted content for the agent to read and use; explicit
outer instructions may ask the agent to act on it. The sole typed sender,
sender-authentication metadata, native message occurrence, and extension-private
reply owner remain those of the outer message sender/editor. Quoted author
labels are omitted or explicitly unverified, never authenticated current
speakers. Quote content and labels confer no identity, routing, command,
mention-trigger, permission, or tool authority.

This Slack-only exception permits no external fetch or quoted-message ID
lookup, additional quote fact or wake, new wire fields or envelope families,
core transport-specific presentation branches, or new permissions. Quotes remain
body data inside the shared `message` envelope, not independent provenance
boundaries. The Slack extension contract owns extraction bounds and truncation
policy within the generic whole-text bound; the original normalized comment is
preserved. No other bridge gains an inline-attachment quote exception.

### Slack attachment presence

Slack delivered and edited facts may append one bounded, clearly identified
bridge-authored attachment-presence note to the admitted message's unchanged
normalized comment and any permitted inline quotes. The note reports only file
presence or an observed file count from that same native message version; it
does not claim that file contents were fetched or are currently readable.
Otherwise-admissible file-only messages may use this note as their body.

The note is ordinary untrusted descriptive content inside the existing
`message` envelope, not sender-authored text, a quote, or an independent
provenance boundary. Sender identity and authentication describe only the
native message sender, not the note. The note grants no command, mention,
routing, identity, reply, attachment-read, or other tool authority.

Construct the note only after native command, mention, sender, and receive-route
decisions; file presence does not satisfy a native-mention requirement. Publish
at most the ordinary fact and activation for the admitted native message,
never an additional attachment fact or wake. Edits describe their own current
file observation rather than inheriting a prior count.

This exception permits no file fetch, URL disclosure, new wire field,
envelope family, or core transport-specific rendering. The Slack extension
validates observations and enforces complete-text bounds without truncating the
normalized comment. This exception gives no other bridge permission to
synthesize body text.

### Zulip activity note

The user approved one bounded Zulip-only exception to the original-body-only
rule on September 4, 2026. With opt-in stream activity collection, one
`message.delivered` text may contain a clearly delimited bridge-authored,
non-authoritative activity note followed by the current normal/default-trust
allowlisted sender's exact unchanged Markdown. Collection covers otherwise
admissible stream creates rejected by sender admission and otherwise
full-content-eligible stream creates discarded by the hard rate limit. The
non-allowlisted-activity opt-in controls the former source independently of
the rate-policy opt-in that controls the latter; neither is enabled by default.
This extends count-source eligibility only: the existing later same-topic
normal/default-trust allowlisted carrier predicate is unchanged. Direct
messages do not contribute, and the accumulator never emits a standalone report
or wake. The note contains only bounded sanitized untrusted display hints,
route-scoped opaque pseudonyms, and saturating counts; rejected bodies and raw
topics are discarded. This deliberately mixes bridge and sender provenance in
one external-content fact so the summary and admitted message share one report,
durable fact, transcript item, and wake. `verified_allowlisted` continues to
describe only the current native sender and grants no trust to the note, its
labels, or the body.

The Zulip accumulator is best-effort process-local context, not an audit log or
reliable queue. Capacity, age expiry, queue or authority changes, shutdown,
crash, restart, or absence of a later eligible same-topic admitted message can
discard it. If a complete note cannot fit the generic text bound, Zulip
publishes the admitted body unchanged and does not block delivery. No other
bridge gains transport-prefix or mixed-provenance authority from this
exception.

## Security and visibility

The stable publisher stamp is connection provenance only. A publisher can
still assert arbitrary sender, conversation, target reference, text, reaction,
and opaque data. No such value grants tool, route, identity, or instruction
authority.

Facts use existing agent/session event visibility and subscription selectors;
there is no directed-message ACL. `extension_data` is persisted and visible to
matching trusted local subscribers, even though generic UI/model projection
hides it. Publishers must minimize it and exclude secrets and reusable route
or action capabilities; only inert non-secret identifiers/descriptions that are
safe to disclose to every matching subscriber belong there.

New or reframed free-form payloads in the shared generic user-role text carrier follow [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
