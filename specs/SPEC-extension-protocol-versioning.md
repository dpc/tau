# SPEC-extension-protocol-versioning: Extension protocol skew admission

## Record justification

The contract is necessarily distributed across the shared protocol DTO, every
Hello producer, harness admission, extension startup sequencing, and
extension-visible event behavior.

## Revision scope

Protocol 30.5 adds the optional `incomplete_thinking` flag to finite failure
reports and retry plans. Older peers omit or ignore the flag and retain
ordinary `unknown` retry behavior for these reports. The display-only
`incomplete_thinking` error category decodes as `unknown` on older peers.

Protocol 30.4 adds optional `HarnessRoleDetails.configured_model`. Older clients
ignore it and newer clients fall back to `model` when it is absent.

Protocol 30.3 adds optional `EventDelivery.tool_start_observer`. For a live
`tool.started`, the harness marks every subscriber except the routed executor
as an observer. Older harnesses omit the flag and older clients ignore it,
leaving name-based dispatch unchanged.

Protocol 30.2 adds optional `restart_running` to `ui_retry_extension_request`.
Older harnesses ignore it. Older clients omit it. Either way, only extensions
with exhausted restart budgets are eligible.

Protocol 30.1 adds `ui.prompt_accepted`, a direct notice that confirms
admission of a correlated visible prompt to an existing agent. Headless UI
clients that require this confirmation must check for support before
submitting the prompt.

Protocol 30.0 starts a new compatibility generation. It inherits the optional
features introduced through 29.65. Their historical minor thresholds describe
individual wire shapes, not permission to operate across majors. Configured
extensions must rebuild together. UI admission stays best-effort; UI blob
operations require the same major. `BlobOp::Open` takes only `key`. It returns
`NotFound` only after it confirms the blob is absent.

The harness selects the
[terminal view](SPEC-terminal-tool-reports-and-canonical-outcomes.md#terminal-views)
after interception so interceptors can inspect and replace the full report.

Protocol 29.65 adds optional recall intent and a recalled flag on initial
prompt failures. Older peers may omit or ignore them. The CLI requires 29.65
before requesting recall so that it can identify its own replies.

Protocol 29.64 adds a directed saved-agent load request and result. UIs must
check the harness advertises at least 29.64 before sending the request.

Protocol 29.63 adds optional `EventDelivery.agent_observation` to correlate
live and replayed agent journal occurrences. Older peers can omit or ignore
it. This identifier grants no authority.

Protocol 29.61 adds the optional `CliMessageRequest.response_schema` field.
Send it only with `wait_response` and only to an admitted harness running
protocol 29.61 or newer. After delivery, only requests that include the schema
can receive a terminal `CliMessageResult::ResponseFailed`. Nonterminal
`CliMessageResult::CorrectionRequested` notices also require the schema and
protocol 29.62 or newer on both the client and the harness. The reply policy
for older clients and ordinary messages stays the same. See
[SPEC-agent-message-delivery](SPEC-agent-message-delivery.md#local-cli-messages).

Protocol 29.60 adds an optional `audio` field to internal prompt Data. Omit it
on older or unknown hosts. Subscribers still receive text-only transcripts on
replay. The harness uses the existing 29.52 ToolData audio representation in
directed provider prompts. See
[transcript audio](SPEC-internal-prompt-submit-requests.md#transcript-audio).

Audio requires a nonempty rendered transcript. In 29.60, interceptors of
`AgentPromptCreated` and `AgentCompacted` receive the same media-free copies as
subscribers, including redaction of existing image bytes and fetchable keys.

Protocol 29.59 adds `error_category`, an optional field for display only, to
the harness-authored standalone compaction failure fact. Older readers ignore
the field, and new readers accept historical failures that omit it. Readers
decode the new `invalid_prompt` and `prompt_flagged` categories as `unknown`
if they don't recognize them. These diagnostics grant no retry or recovery
authority.

Protocol 29.58 adds optional harness-authored
`ToolInvocationPolicy.standalone_search`. Older readers ignore it and older
harnesses omit it. The built-in provider requires the binding to run standalone
search. Older providers lack the matching scoped declaration and model tag.

Protocol 29.57 adds live socket capabilities and follows the 29.32 socket
activation and private delivery rules below. Both Hello and Configure must
advertise support. Configure separate grants for the exact extension
instances that call `ListenCapability` and `AttachCapability`; neither
grant confers the other. See
[Sharing](../docs/sharing.md#live-socket-capabilities).

`Published` returns a random 256-bit bearer: `tau-socket:` followed by 64
lowercase hex digits. The connection-local endpoint owns withdrawal. This
flow uses no watch, listing, named service lookup, or session connection.

Attachment resolves locally first and tries peers only if the bearer is
absent locally. Each `Open` permits one publisher offer and at most one
established backend connection. If a target resolves to multiple addresses,
the adapter may try another address only after a definitive connect failure
and must stay within the same offer and deadline. Use `Reject` on the listener
to decline the offer. `Accept` establishes a duplex stream with the existing
credit and FIN semantics.
Owners must handle cancellation and ambiguous results without automatic
retry. Worker or link loss resets dependent resources; replay restores none.

`SharedStream` marks a bearer stream requiring a final receipt. After
sending its own FIN and admitting the peer FIN and all preceding bytes to
its FIFO, each harness sends a receipt. `Drained(true)` confirms both
receipts at that end, without waiting for application consumption. If
receipt fails after both FINs are committed locally, `Drained(false)`
fails `wait_closed()` but preserves the final readable bytes and EOF.
This lets the owner revoke immediately after successful `wait_closed()`.

Protocol 29.56 reserves `tau:direct-message-backing` for one function per
configured MessageBridge. Pair it with `tau:route-backing-only`. Role tag
matching ignores both markers. Extensions must withhold both markers and the
optional `MessageDelivered.read_only` advice unless the first Configure
advertises support. For older facts, `read_only` defaults to `false`.

Protocol 29.56 adds optional harness-authored `MessageDelivered.message_options`.
Older subscribers ignore the names and older facts omit the hint. See
[SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md#sender-resources-and-native-addressing).

Protocol 29.55 reserves `tau:route-backing-only` in `ToolSpec.tags`.
The backing retains its ordinary selection and grant checks for outbound
routes. The marker never matches tool policy patterns. The harness omits
the tool from prompts and exec catalogs, rejects standalone invocation and
omits the backing field from action descriptions for these routes. Logical
web policy selects callable tools, so the harness rejects marked declarations
with public names `web_search` or `web_fetch`. Extensions must omit the tag
on older hosts.

Protocol 29.54 adds the optional `tools:scheme-exec-grammar` model tag.
For tagged models only, the harness adds `x-tau-scheme-exec` to its Scheme
Function `exec.code` schema. The provider consumes this annotation before
sending tool definitions. Older peers omit the opt-in decoding hint. Call
authority and evaluation are unchanged.

Protocol 29.53 gates remote inter-harness operations on authenticated probes
and directional project policy at both endpoints. Older peer harnesses can
complete Hello but cannot exchange discovery results, consent snapshots or
messages. See [SPEC-tau-harness-peer-routing](../crates/tau-harness/specs/SPEC-tau-harness-peer-routing.md).
Configured extension and UI admission are unchanged.

Protocol 29.52 adds `Audio` and `AudioReference` tool output. The utility
declares `read_audio` only to 29.52+ harnesses. The model tag
`tools:audio-results` covers native and background audio without changing
the closed input modality enum. The harness requires both the tag and
provider protocol 29.52, omits audio on other routes and removes both
variants before generic delivery. Older peers continue without audio.

Protocol 29.51 adds optional harness-authored \`ToolUseState.parent_call_id\`
on live codemode child terminals. Older subscribers ignore the
display correlation. This does not change tool admission or persistence.

Protocol 29.49 adds `agent.exec_final`, a harness-only durable assistant
answer. The harness sends it only to peers that support it. Older subscribers
continue to receive the provider and tool events.

Protocol 29.46 adds optional `provider_content` to `ToolBackgroundResult`
and `MessageItem`. Absence means text only. Older peers can ignore the field;
the sandbox image helper requires a provider that supports 29.46.

With protocol 29.45, producers can use a larger machine capture for `exec`
children. They use `ToolStarted.parent_call_id` without a revision check.
Upgrade the harness and extensions together. A 29.44 harness can ignore the new
`shell_capture` alongside `aggregate_body`, but its lower limits may reject
larger captures. Older producers omit split streams; absence does not mean
the streams were empty.

With protocol 29.44, the harness performs
[terminal view selection](SPEC-terminal-tool-reports-and-canonical-outcomes.md#terminal-views)
before interception. Producers supply the same result or error details
regardless of call mode. Both sides must support 29.44 to send the report-only
`aggregate_body`. If the harness is older, the sender selects the existing
payload shape before transmission. Older producers send preselected reports.

When both the harness and the registering connection support protocol 29.43,
the harness gives ordinary extension functions an `exec` signature at
registration. It uses a usable explicit signature or derives one from the input
schema if the signature is missing or malformed. `tool:direct-only` takes
precedence over a signature. To opt out on older harnesses too, omit the
explicit signature. Older or unknown registering versions still need a usable
explicit signature for `exec`. The tool declaration and call authority stay
the same.

Protocol 29.42 removes the intent field from native `Admit` and `Reconcile`.
Both sides require 29.42 for these operations and their pinned acceptance.
The harness rejects these requests from older clients before arbitration so
an older lookup cannot create input. Other routing remains available under
minor version skew.
See [SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md).

Protocol 29.41 adds the optional `dispatch_to_first_semantic_us` field to
reports and canonical events for ordinary response completion and attempt
failure. Older writers omit the field; older readers ignore it. See
[SPEC-provider-response-streaming](SPEC-provider-response-streaming.md).

Protocol 29.40 adds session prefixes to `session.peer_lane_changed`.
Subscribers below 29.40 skip those changes. Tau selects prefixes locally and
keeps the peer selection, callback, and receipt formats unchanged.

Protocol 29.39 adds optional `peer_address` to both agent message projections.
Older readers may ignore the field. If it is absent, the projection has no
record of the original address. Peer authentication, routing, and
acknowledgement stay the same.

Protocol 29.38 introduced `ChannelRouteOperation::Admit` and `Denied`. In
29.38, a native route change that names the issuer as the target denotes
inbound denial.
Subscribers below 29.38 skip those changes. Older selection operations return
`Inactive` for fresh input that matches a denial. Canonical acceptance and
receipts stay the same.

Protocol 29.37 lets a route assignment identify an optional message occurrence
in the issuer's journal. Older readers may ignore the field. Copying the message
to a local worker requires no new peer exchange or native delivery.

The endpoint and delivered fact carry optional `route_origin` fields that
preserve the native sender binding for handoff. If the fields are missing,
Tau cannot forward that occurrence. Ordinary acceptance and deduplication
stay the same.

Protocol 29.36 allows an authorized exact worker send to fall back to the peer
main when the receiver has no matching rule. Both hosts check the revision
before using this fallback. Direct and
connected pins carry the intended worker creation on this path. Subscribers
below 29.36 skip peer lane events with denied authority. The 29.24 peer
approval exchange is retired: a query cannot create a local request or grant.

Protocol 29.35 lets a main delegate direct contact with a peer main to one local
worker. Both hosts need this revision to deliver a main's message directly to
the worker, let the worker reply directly to the peer main, or route an explicit
main address to the delegate. The independent lane's `remote_main` may now equal
its source. Existing worker pairs retain their reciprocal authorization and
wire representation.

Protocol 29.34 adds `response_phase` as an optional `tool.started` invocation
policy field.
If a prompt includes a tool tagged `tau:response:barrier`, the harness pins the
selected connection for that tool and its siblings. Direct starts on that
connection carry the provider declaration ID and the count of preceding barrier
declarations on the connection, including rejected ones. Only the executing
extension orders effects. New shells advertise the tag and ordering guidance
only after Configure confirms support. Older peers retain independent execution.
See
[SPEC-tau-ext-shell-directory-locking](../crates/tau-ext-shell/specs/SPEC-tau-ext-shell-directory-locking.md).

Protocol 29.33 limits Blob upload IDs to live uploads. Older clients can still
upload. If they retry a consumed ID, the new harness returns the existing
`Unavailable` error. New clients can use older harnesses without relying on
receipt recovery. The wire format stays the same.

Protocol 29.32 adds private named socket requests and deliveries. Runtime
extensions check Configure for harness support, and the harness checks Hello
before use. Older peers can run ordinary workloads. The SDK reports named
sockets as unsupported when used against an older harness. Inspection has no
service discovery.

After local Ready, the SDK's first socket worker sends a private `Activate`
probe. The SDK waits for the harness to reply with `Active` before setting up
listeners or watches. Ready never waits for socket setup. Raw clients may skip
the probe. The harness holds socket requests, including the probe, behind the
same global activation barrier as other operational traffic.

Once active, a configured instance may export a listener or watch an exact
(publisher instance name, service name) pair. Each watch receives a
snapshot first, then availability and withdrawal notifications in order.
Attaching requires a live watch and the exact registration generation.
Neither end can send data until the publisher accepts the open. In each
direction, the receiver returns credit only after consuming the entire chunk.
FIN follows queued bytes in order without waiting for consumption and leaves
the reverse direction open. Both ends can finish writing before they read.
Disconnect, withdrawal or shutdown resets dependent operations; consumer
detach affects only its own streams. Sockets are live-only, grant no activity
lease and never resume.

Protocol 29.31 adds optional `instruction_diffs` to the discovery receipt in
`agent.user_message_injected`. Older readers can ignore the field and still
decode the complete instruction items. The harness renders the chosen
projection in the model context.

Host protocol revision 29.30 adds the optional `intended_recipient` field to
`agent.message_received`. When both peer hosts support this behavior, an
authorized exact send to a worker with no receive assignment can land on
canonical main. Older event readers ignore the field. Ordinary mixed-host
sends still report the actual recipient. A legacy ACK with `review_recipient`
still reports acceptance for review, not delivery to the worker. This host
revision requires no SDK or extension release and no extension rebuild.

In protocol 29.29, native sends and named actions use the exact locator
of a live resource, including private offers for actors who already have
authority. A bridge can check the live Configure revision before using a
sender resource for a send or action. Peers on different revisions can still
use ordinary offers and delivery. New harnesses reject legacy offers that
carry per-occurrence ownership rather than widening them. On replay, the
harness ignores historical delivery handles.

Protocol 29.28 adds the optional `exec_signature` field to tool registrations
and the optional `model_visible_name` display alias to `tool.started`. Before
29.43, the harness offered tools without a signature for direct calls only.
Older readers ignore both fields. The harness routes calls by the registered
backing name.

Protocol 29.27 adds the optional `parent_call_id` field to `tool.started`.
Its presence identifies a codemode child for UI presentation, including
visibility and summaries. Starts without a parent remain ordinary calls.

Protocol 29.26 adds the prompt-only `websocket_request_difference` private
provider capture class. Providers submit it only if the live Configure advertises
support. Older harnesses keep their existing captures and request behavior.

Protocol 29.25 adds the optional harness-authored `accepted_trailer_text`
field to canonical responses. Older readers ignore it. Historical terminals
without this field retain their recorded text; Tau never guesses omitted
bytes from a raw sidecar. See [SPEC-provider-history-continuity](SPEC-provider-history-continuity.md).

Protocol 29.24 adds the `RequestMember` selector and peer route query and
response frames. The initiator checks the negotiated revision before writing
the selector or either frame. The receiver requires peer-client admission and
a compatible 29.x revision with minor version 24 or later. Subscribers on
older revisions skip receipts that contain the new peer request or decision
variants. Older peers can still use ordinary routes but cannot negotiate
missing worker routes.

Protocol 29.23 lets configured bridges opt proactive message offers into exact
locator addressing. Missing opt-in keeps older offers private. Bridges on
older connections cannot opt in.

Protocol 29.22 adds exact-worker discovery, plus worker-to-worker submission
and callbacks, to the direct peer transport. Both endpoints check protocol
support before sending any worker select, submission, or callback. The harness
still reads existing connection-backed lane policy. Subscribers on older
revisions skip the new independent worker lane facts.

Protocol 29.21 requires a purpose for each new route assignment and adds a
worker receipt tied to the assignment's generation. Removals use the same wire
kind with distinct notice IDs. New notices use ordinary activation; historical
pull-only receipts retain their original delivery advice. The harness can read
older assignments without a recorded purpose and need not send receipts for them.
Older wire subscribers skip the new receipt kind. The native handoff and peer
message pins do not carry the purpose.

Protocol 29.20 adds submission and callback frames for direct messages
pinned to the sending and receiving mains. Both processes check the negotiated
revision before sending either frame.
Explicitly connected peers still use the 29.18 path.

Protocol 29.19 adds private handoff of idle conversations between a configured
tool provider and the harness. Both check the negotiated version before using
the new route requests or directed control. The optional
`ToolStarted.invocation_policy.live_handoff` binds a native tool invocation
to the current slot, revision, assignment, and loaded endpoints. Older
subscribers can ignore this field. Replaying a start does not restore authority.

Protocol 29.18 adds directed submission and authentication for connected peers.
Ordinary inter-session delivery requires both processes to support 29.18 in the
same major. The harness rejects raw message requests. Live subscribers on
earlier revisions cannot receive the lane policy event or outbound review
events with pinned identities. Earlier binaries cannot reopen journals
containing those records.

Protocol 29.17 adds exact-session peer consent probes and local consent
decisions. To exchange consent snapshots, both peer processes must support
29.17 in the same major. During live delivery, the harness skips
`session.peer_consent_changed` for incompatible subscribers. Older binaries
cannot reopen a journal containing that event.

Protocol 29.16 adds live base receipts and directed native fact publication.
Both peers require negotiated support for these operations. Pinned
acceptance replies on older revisions omit the optional witness. Cold replay
restores the facts. It does not restore authority to publish a mutation or
confirm another outbound effect.

Protocol 29.15 introduced directed native-create reconciliation and a
correlation for pinned acceptance. Both sides check the negotiated revision
before using either. Earlier journals lack the optional canonical source
binding, so reading an old record cannot establish a verified reconciliation
receipt.

Protocol 29.14 adds private native dispatch for opted-in bridges. Both sides
check the negotiated revision before sending outbound requests or invocations.
Optional reply handles serve as lookup hints and confer no authority on replay.

Protocol 29.13 adds directed channel-route requests and results, pinned
acceptance, and the durable session route-policy event. New clients check the
live Configure capability. The harness skips the event for incompatible
subscribers, and older harnesses cannot read journals that contain it. The
optional delivered-message source locator grants no authority.

Protocol 29.12 adds a directed private action result. Extensions check the live
Configure version before sending one and withhold private output on older
hosts. Existing public action reports and UI result delivery remain unchanged.
Upgrade the CLI before entering `:gccp connect` credentials: older clients
cannot redact their own drafts and history. See
[SPEC-action-declarations-and-outcomes](SPEC-action-declarations-and-outcomes.md).

Protocol 29.11 adds an optional `section` field to prompt fragments. Older peers
ignore the field. When it is absent, a newer harness chooses a default based on
the fragment's source. The field changes layout without changing authority.
Source SDK 0.54.0 adds the Rust field and leaves existing constructor calls
valid.

Protocol 29.10 adds `message.moved_reported` and durable `message.moved`. Bridges
check the live Configure version before emitting the report. The harness skips
both variants for subscribers and interceptors that cannot decode them.
Existing journals need no migration. Older harnesses cannot replay journals
that contain a move. See
[SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md).

Protocol 29.9 adds optional captured-turn parts to internal Data prompts.
Earlier readers see the original unsplit Data.
See [SPEC-internal-prompt-submit-requests](SPEC-internal-prompt-submit-requests.md).

Protocol 29.8 uses the streaming `MetadataV2` identity for new blob uploads.
The harness and SDK still verify existing blobs and receipts under their stored
schemes. Older peers cannot upload to 29.8 using `MetadataV1` or decode
`MetadataV2` descriptors, including those in typed image reference history.
New builds can read older image records. Upgrade blob and image peers together.
Other operations still use best-effort minor-version admission within the same
major version. The upgrade requires no store or journal migration.

Protocol 29.7 adds optional `prompt_trigger_fresh` metadata to live prompt-start
deliveries. Older subscribers ignore it. Freshness is relative to the harness
run that delivers the start, not the subscriber's connection. Consumers that
require fresh triggers treat a missing field as unknown, including on older
harnesses and on replay.

Protocol 29.5 adds optional `display_text` to delivered-message reports and
facts. Older peers ignore it and keep using the delivered `text` in transcripts.
Newer peers also use `text` for records from producers that omit the field.
Model projection and retry identity are unchanged.

With protocol 29.4 and source SDK 0.49.0, an attached UI can omit the extension
name from its event-stats request to get a bounded connection overview. Before
omitting the name, clients check the version the harness advertises. Requests
that include a name keep the same wire shape.

Protocol 29.3 adds optional passive-context `kind` and extension prompt-source
`timer_fired` metadata. A 29.2 extension can still decode the existing events;
the new fields are ignorable and no closed semantic-span variant was added.
An older passive producer gets the generic frame from a 29.3 harness. An older
harness ignores the passive request kind and continues to use `extension_output`.
New canonical passive facts still store the generic frame, so older harnesses can
also replay those journals.
An older interceptor that omits the new metadata in a replacement leaves the
original occurrence intact.

Protocol 29.2 and source SDK 0.48.0 add the transient, harness-authored
`agent.attention_requested` event. Peers that advertise 29.2 or a later 29.x
minor version can receive it. Delivery to older peers stays the same.

Protocol 29.1 and source SDK 0.47.0 add skill catalogs served by the owners of
the files. Both peers must advertise support: the producer sends its version
in Hello and the harness sends its version in Configure. If either omits its
version, the peers don't use this capability. Older peers can still exchange
captured project instructions. A new harness does not count an old producer's
path-only skills toward required skills, and a new producer does not send
path-only skills to an old harness. Read requests, replies and catalog
acknowledgments are directed and transient.

Protocol 29.0 and source SDK 0.46.0 use **blob** for the shared store and its
directed requests, results, limits, typed references and tool grants. Rebuild
configured peers together: a Protocol 29 harness rejects 28.x peers before
configuration. Existing journal provenance rules still apply. By default,
the harness refuses journals marked with an earlier major version and leaves
them unchanged. The [offline store move](../docs/blobs.md#upgrade-the-store-from-protocol-28)
preserves stored objects and their keys without making those journals readable.

Protocol 28.5 and source SDK 0.45.0 remove `ProviderTokenUsage.stats`.
Usage records describe one response at a time. Older peers read a missing
snapshot as zero totals and an empty model map. Newer peers ignore the old
field. Older journals and journals with both record shapes need no migration.
Readers that need cumulative token or cost totals sum the relevant accounting
facts. That calculation does not recover the former runtime request counts.

Protocol 28.4 adds a durable compaction archive locator. Peers older than
28.4 receive no new event tag on live delivery or replay; their existing
prompt-start locator remains available.

Protocol 28.3 qualifies a planned recovery on a canonical terminal with an
optional digest of the oversized ordinary input rejected before delivery.
Older subscribers still see the existing planned disposition and ignore the
digest. Provider reports cannot author this proof.

Protocol 28.2 retires the optional standalone historical byte budget in
provider model metadata. Older harnesses can read declarations without it;
newer harnesses ignore the old field and send the full provider-closed history
first. An older provider may still reject that request against its local byte
limit without authorizing retreat. Existing compaction records remain readable.

Protocol 28.1 / source SDK 0.44.0 add main-agent timer preset outcomes.
Only peers advertising support receive the new event tags in live deliveries,
replay, or interception. Existing 28.0 histories remain readable.

Protocol 28.0 and source SDK 0.43.0 require `ToolSpec.cancellable` and move
explicit tool cancellation timing into the harness. Older declarations cannot
decode without the required capability; extensions must not retain model-tool
execution timers where the harness now owns them. Configured peers rebuild
together and major-skew admission rejects 27.x before configuration.
The transient `tool.cancellation_scheduled` event provides information only;
`tool.cancel_request` remains the effective immediate request.
See [SPEC-tool-cancellation-scheduling](SPEC-tool-cancellation-scheduling.md).
These source changes are unpublished and do not activate a runtime.

Protocol 27.0 and source SDK 0.42.0 move logical provider retry ownership to the
harness. The admission capability uses content-free Prepare/Prepared/Ready,
single-use Execute/Release, and finite failure/profile reports. Canonical
failed-attempt facts own retry debt and fresh successor IDs; an older builtin
provider's same-prompt retry loop is not interchangeable with this contract.
Configured extensions must rebuild together; the major-version gate rejects
26.x before configuration. Existing journal framing and unsupported-format
policy do not provide a migration path. See
[SPEC-provider-attempt-retries](SPEC-provider-attempt-retries.md).

Protocol 26.0 and source SDK 0.41.0 carry stable summary-envelope admission
clocks. Older ChatCompletions providers validate the exact untimed continuation
steer and are incompatible with timed steers. Configured extensions must rebuild
together; the major-version gate rejects 25.x before configuration.
`LocalSummaryContinuationStep.recorded_at` is required on the wire. Fresh live
transactions supply nonzero clocks; explicit zero preserves unknown historical
time. `AgentPromptCreated.summary_time` remains optional for ordinary prompts
and historical requests with unknown clocks. Fresh summary requests supply the
nonzero original admission clock across retries and continuations. Routing,
retry, persisted defaults, journal framing and authority semantics remain
unchanged. This revision does not publish packages or activate a runtime.

Protocol 25.5 adds the UI-only `"when_quiescent"` delivery policy to
`UiPromptSubmitted`. Its existing optional duration wire shape and omitted-advice
defaults remain valid. New interactive UIs queue with this policy or submit with
explicit zero delay. Older harnesses cannot decode the new policy, but duration
submissions and other existing UI requests remain usable, so this is a minor
revision under best-effort UI admission. There is no silent fallback from queued
to interrupting input. Rebuilding Rust consumers wrap UI duration advice in
`UiPromptDelivery::Delay`; other producers retain `Option<Duration>`.
This change neither publishes packages nor activates a runtime.

Protocol 25.4 and source SDKs `dpc-tau-proto` and `dpc-tau-client` 0.40.0 add
optional original internal content to submitted and steered prompt facts for UI
display. Older peers may ignore it; newer readers use the existing text fallback
when it is absent. Model bytes, provenance, authority, activation and journal
framing remain unchanged. Source consumers that rebuild must initialize the new
optional fields. This change does not publish packages or activate a runtime.

Protocol 25.3 and source SDKs `dpc-tau-proto` and `dpc-tau-client` 0.39.0 add
optional `AgentStatsUpdated.queued_context_items` for incoming-message queue
annotations. Older 25.x peers may omit or ignore it; ordinary message delivery
still works without the annotation. The snapshot reports existing scheduler
ownership without changing delivery policy, durable lifecycle, or journal
framing. These source changes do not publish packages or activate a runtime.

Source SDKs `dpc-tau-proto` and `dpc-tau-client` 0.38.0 retain protocol 25.2.
They change the public Rust projection API to allow a valid message fact with no
model item: known-equal edits are suppressed without marking the canonical fact
invalid. Callers rebuilding against the new SDK must handle the optional item.
No wire DTO changes; existing 0.36.0 and 0.37.0 producers remain compatible and
need no migration for this core rendering correction. This source change does
not publish packages or activate a runtime.

Protocol 25.2 and source SDKs `dpc-tau-proto` and `dpc-tau-client` 0.37.0 add
optional `MessageEdited.previous_text`. New core projects one concise, stateless
before/after notification per edit, with an explicit fallback when the snapshot
is absent or exceeds 131,072 bytes. Existing 0.36.0 / 25.1 producers remain
compatible and may adopt the field independently. Adopters assume new core; there is no added
negotiation or old-core fallback. The source versions do not publish packages,
deploy producers, or activate a runtime.

Protocol 25.1 and source SDKs `dpc-tau-proto` and `dpc-tau-client` 0.36.0 add
optional receipt-relative delivery advice and requester-directed current
scheduler-pending reconciliation. Omission retains source defaults; exact
`Duration::MAX` means pull-only. Only adopting bridges send the new RPC, and the response goes only to its
requester. Unrelated 25.x extensions need no coordinated rebuild. New consumers assume the updated core, with no feature negotiation or
old-core fallback. Core must precede adopters; source version changes do not
publish packages or activate a runtime.

Protocol 25.0 and source SDKs `dpc-tau-proto` and `dpc-tau-client` 0.35.0
classify model context independently of envelope presentation and provider wire
roles. The contract requires authority on trusted spans and internal text,
discovery source scopes, the `ToolData` context role, the `DelegatedTask` prompt
source, and typed `InternalPromptContent::Notice`/`Data`. Old readers cannot
decode these records; configured extensions, providers and UIs must rebuild
together. Internal prompt producers select Notice for configured instructions
and Data for observations, rather than encoding authority in body tags. The
authenticated delegated-task source leaves mutable task text unspanned as
User/AgentContext and marks bootstrap spans as System, so an intercepted
replacement cannot leave stale task byte spans. Journal framing, routing and
receipt authority do not change. These source changes do not publish the SDKs or
activate a runtime.

Protocol 24.1 and source SDK 0.34.0 introduce shared producer message and notice
content. Plain agent messages and advisory notices retain their existing wire
forms; new readers also accept rich objects, including unfamiliar notice-role
strings.
Older peers can still exchange plain content but cannot decode rich agent
messages. External delivered-message custom attributes are additive. SDK
acceptance refuses rich attributes or notice content before 24.1 because older
hosts could silently discard them. The source API changes require consumers to
rebuild when adopting this SDK; this change does not publish packages or rebuild
out-of-tree extensions. Journal framing, routing and receipt authority do not
change.

Protocol 24.0 and source SDK 0.33.0 add closed peer-review variants for outbound
retention and local coordinator guidance, plus a durable review-decision event.
Configured extensions and UIs must rebuild together; old readers cannot decode
these variants. Inter-harness message RPC remains unchanged; each session
independently applies its own review gate. Journal framing and ordinary writeback
crash guarantees remain unchanged. This source revision neither publishes the
SDK nor activates a runtime.

Protocol 23.4 and source SDK 0.32.0 add optional display-only connection IDs to
delivered messages. Both SDK acceptance methods require major 23, minor 4 or
later when the field is present, because older hosts may silently ignore it.
Notice-only requests retain the 23.3 minimum and plain requests retain 23.2.
The canonical sender and all previous acceptance digest inputs stay unchanged;
only the new display field is excluded. Acceptance freezes the first display
snapshot, including absence. This additive revision does not change routing or
journal framing.

Protocol 23.3 and source SDK 0.31.0 add optional locally configured endpoint
incoming-notice snapshots to delivered messages. Older hosts may ignore the
field, so the SDK refuses notice-bearing acceptance requests unless Configure
advertises 23.3 or later in major 23. Notice-free requests retain the 23.2 minimum.
This additive revision changes neither journal framing nor receipt authority,
and does not publish the SDK or activate a runtime.

Protocol 23.2 adds directed opt-in message acceptance and an optional canonical
idempotency marker. `AcceptNew` and `ExistingOnly` first ship together; both SDK
entry points require Configure to advertise 23.2 or later in major 23 before
sending. An older host could ignore existing-only policy and admit new input.
SDK 0.30.0 uses this guard for both methods. Older peers ignore the optional fact
field and continue ordinary message behavior; newer callers refuse unsupported runtimes locally,
without falling back to reports. This minor additive revision does not publish the
SDK or activate a runtime.

Protocol 23.1 adds optional updated-item identities to discovery deliveries.
Older peers ignore the markers; newer peers default their absence to an empty
list. Mixed versions retain workable discovery behavior without changing journal
framing, activation, or receipt authority. This revision requires no major version
bump and does not publish the SDK or activate a runtime.

Protocol 23.0 is a major revision that adds the harness-owned `NativeCapturedOutput`
variant to a closed presentation enum. Opted-in tools that complete in the
foreground deliver accepted chunks and the final tail through their native tool
result; background and historical receipt carriers remain unchanged. Older peers
cannot decode the new variant in prompt results or canonical events, so configured
peers must rebuild together. Journal framing, SDK publication, and runtime
activation do not change.

Protocol 22.0 binds artifact filename and MIME metadata into immutable identity.
Begin requires the new scheme; descriptors carry it through storage and clients.
UI listing returns stored metadata without header classification. Old peers hash
different preimages, so configured peers must rebuild together. Legacy
payload-only short-key objects and receipts remain readable; no history migration,
SDK publication or runtime activation is implied.

Protocol 21.0 adds ordered tool-output reports and canonical source facts,
declaration-frozen streaming policy, bounded typed final captures, and native
stream-completion receipts. All background waits now return successful typed
completion receipts rather than copies of source output; `complete_only` suppresses
nonterminal tool wake causes without discarding capture. Configured extensions
and UIs must rebuild together. Existing journal framing and crash guarantees
remain unchanged; SDK publication and runtime activation are separate operations.
See [SPEC-streamed-tool-output](SPEC-streamed-tool-output.md).

Protocol 20.1 adds optional `compaction_recall_artifact` metadata to
`agent.prompt_started`. Older readers ignore it; new readers treat omission as
unknown. The locator leaves compaction, retention, replay authority, and journal
framing semantics unchanged. Rust consumers constructing `AgentPromptStarted`
literals must initialize the field. No coordinated rebuild is required, and source
changes do not publish the SDK or activate a runtime.

Protocol 20.0 / source SDK 0.28.0 remove deprecated full-digest artifact keys.
Only the fixed 24-lowercase-hex identity is accepted in references and typed DTOs.
Rebuild configured extensions and UI peers together before activation. Old full-key
typed image/history records and upload receipts no longer decode; plain-text
history, current short-key records, and physical full-digest object paths remain
unchanged. There is no migration. Source changes do not publish the SDK or deploy
a runtime.

Protocol 19.1 / source SDK 0.27.0 add optional same-snapshot compaction
effectiveness estimates to the canonical boundary. Older readers ignore the field;
new readers treat omission as unknown. Enum, admission, replay authority, and
journal framing remain unchanged. Rust consumers constructing `AgentCompacted`
literals must initialize the new field. SDK publication and runtime activation remain
separate; this compatible minor revision does not require a coordinated rebuild.

Protocol 19.0 / source SDK 0.26.0 emit fixed 96-bit artifact keys (24 lowercase
hex digits, no algorithm label). Older peers reject these keys, so configured
extensions and UI peers must rebuild together. At that revision, parsers retained
deprecated full keys; protocol 20 removes them. Journal framing, existing artifact
bytes, and storage paths do not change. SDK publication and runtime activation remain
separate.

Protocol 18.0 / source SDK 0.25.0 use a fixed 32 MiB outer message ceiling and
512 MiB artifact object ceiling, with Configure carrying independent operational
stored/expanded limits. Older peers reject larger objects or frames, so
configured extensions and UI peers rebuild together. Artifact chunks remain
1 MiB; general messages do not gain automatic chunking. Existing semantic
producer, client queue/admission, debug and durable record budgets do not grow.
Event-log framing remains unchanged; archive bytes do not enter journals. These
source changes neither publish the SDK nor activate running installations.

Protocol 17.0 and source SDK 0.24.0 add local encoded-message and peer WebSocket
1009 failure variants, a standalone message-size failure reason, and a
growth-stopped recovery disposition. Compaction reports, canonical terminals,
and accepted boundaries also carry optional ordinary-input byte comparisons.
Configured extensions and UI peers must rebuild against these enum additions.
Existing journals decode with an unknown comparison when the field is absent.
Journal framing is unchanged; old binaries cannot decode newly emitted enum
values. These source changes do not publish the SDK or activate running
installations.

Protocol 16.8 adds optional harness-canonical `interrupted_retry` metadata to an
ordinary Error terminal. Provider reports cannot author it. Older readers ignore
the field and see an ordinary failed request; older harnesses may stop at that
error rather than resume the owed inference. This safe degraded behavior does not
require a coordinated extension rebuild. Source consumers constructing
`ProviderResponseFinished` literals must initialize the new field; SDK publication
and runtime activation remain separate.

Protocol 16.7 adds optional package release and source revision metadata to Hello.
Older 16.x peers may omit or ignore it; admission is unchanged. Proto/client
source SDK 0.22.0 exposes the new field and caller-owned build helper. The
harness keeps this diagnostic data only for the current connection and reports it
for ready instances through `self_info`. It never journals the data or uses it for
authority.
SDK publication and external extension adoption remain separate.

Protocol 16.6 adds optional publisher-scoped message links to delivered, edited,
and sent facts and reports. Older 16.x readers may ignore the links; omitted
fields preserve prior rendering. SDK 0.21.0 exposes the new public fields.
The shared renderer preserves `message_ref` and adds available root, previous,
and immediate-reply IDs for bridge-owned read tools. Event families, journal
framing, activation, and write authority remain unchanged. Publication and bridge
adoption remain separate from activation. See
[SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md).

Protocol 16.5 adds an optional canonical-main target to bridge receiver requests.
Omitted targets preserve ordinary behavior. The original 16.x SDK required
Configure's advertised revision to be at least 16.5 within 16.x because older
harnesses could ignore the constraint. After coordinated major migrations, the
current SDK requires Configure's advertised protocol major to match its compiled
major, currently 21, and accepts all minors within that major. Missing revisions
and other majors, including future majors, fail closed. Protocol 16.5 marks the
historical introduction, not permission for cross-major use. The public
request and config fields first appeared in source SDK 0.20.0.
Journal semantics and canonical main identity facts are unchanged. SDK/source
publication and deployment remain separate operations.

Protocol 16.4 adds optional descriptive native reply context to delivered and
edited reports and facts. Shared projection renders supplied parent text in a
`quoted_message` envelope adjacent to `message` within one `MessageItem`, not a
second delivery.
Older readers may ignore this field; absent fields preserve prior projection.
Delivery, activation, authority, durability, and journal framing are unchanged.
The proto/client source SDK 0.19.0 includes this field. Publication and producer
adoption remain separate.

Protocol 16.3 adds optional descriptive native mention evidence to delivered and
edited message facts and reports. Missing evidence remains unknown; older readers may
ignore it. Delivery, activation, authority, durability, and journal framing remain
unchanged. The new public struct fields require proto/client source SDK 0.19.0;
existing 16.x extensions need not rebuild unless they adopt the new producer API.
Publication, external producer rebuilds, and activation of installed binaries are
separate operations.
SDK 0.18.0 and the application 0.3.0 release remain immutable and independent.
See [SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md).

Protocol 16.2 adds optional typed discovery snapshots, passive user-message
receipts, and full initial preview content. Configured providers still receive the
ordinary materialized user context, and workdir tools retain their existing
results. Older observers may ignore the metadata and omit discovery-only display;
ordinary work remains usable. New CLI previews require an updated harness for
the optional preview field. No coordinated extension rebuild, SDK publication,
or runtime activation is implied. The new metadata defaults to absent in older journals;
older harnesses do not reconstruct these new delivery receipts.

Protocol 16.1 adds the optional delivered-message `presentation=notification`
hint. Updated readers omit only model-facing message and sender references and
sender display; older readers ignore the field and retain full presentation.
Delivery identity, validation, acknowledgement, trust and activation are unchanged.
Mixed 16.x peers remain compatible without a coordinated rebuild. The source SDK
is proto/client 0.17.0 because the new public field breaks existing Rust struct
literals; publication and activation are separate operations.

Protocol 16.0 adds an optional canonical session main identity, distinct runtime
unavailability, UI main demand, protected main unload, and peer review metadata.
Configured extensions must rebuild with proto/client SDK 0.16.0. A peer review
acknowledgement identifies main as the recipient and names the intended worker
separately. Consumers must not treat it as confirmation of worker delivery.
Main ownership survives runtime unavailability. New readers accept older mainless
history; old readers cannot decode the new variants. Journal framing is unchanged.
Source readiness does not imply SDK publication or activation. See
[SPEC-session-main-agent](SPEC-session-main-agent.md) and
[SPEC-agent-message-delivery](SPEC-agent-message-delivery.md).

Protocol 15.0 adds `MessagePhase::PartialAnswer` and
`ProviderStopReason::Continue`. The phase preserves partial-answer text without
making it a final answer; only `Continue` requests another sample in the same
outer turn. Configured extensions and UI peers must rebuild together with
proto/client SDK 0.15.0. Neither variant grants extensions send, route, or
scheduling authority. New readers accept older journals, but old readers cannot
decode records containing the new enum values. Journal framing is unchanged;
there is no downgrade migration. See
[ARCH-tau-proto](../crates/tau-proto/specs/ARCH-tau-proto.md).

Protocol 14.0 adds a distinct prepared-image reference content variant and a
harness-authored per-invocation image-storage policy. Configured extensions must
rebuild together with proto/client SDK 0.14.0; changing only an advertised version
does not handle the new enum or policy field. New readers retain old inline image
history, while old readers cannot decode reference-bearing records. Journal
framing is unchanged. Durable persistent image invocations select Artifact under
captured scoped authority; ephemeral/memory-only invocations retain Inline.
At introduction, canonical admission verified and rooted actual prepared bytes, and consuming
providers resolve references before submission. Package publication, compatible
external rebuilds and deployment remain separately coordinated operations.
See [SPEC-typed-image-tool-results](SPEC-typed-image-tool-results.md).

Protocol 13.1 adds UI-only bounded artifact discovery and permits authenticated
exact-session UIs to read originals for explicit clipboard export. UI clients
withhold the new operations until SessionAccepted advertises 13.1 or newer.
Configured extensions gain no enumeration; their existing operations and
journals are unchanged. The public enum additions use source SDK 0.13.0.
This source change does not publish packages or activate installed binaries.

Protocol 13.0 adds generic authenticated delivery publisher metadata, custom
agent privacy scope, and typed passive context append requests, outcomes, and
durable facts. It retires live first-party shell events in favor of opaque
extension-owned interaction. Configured extensions must rebuild together;
proto/client SDK 0.12 carries the source-incompatible DTO additions. Historical
shell journals remain readable by new binaries, but old binaries cannot read
new passive-append facts. Journal framing is unchanged. No automatic migration,
extension activation, or package publication is implied.

Protocol 12.0 adds typed `local_summary_unusable` provider and durable failure
variants plus bounded strict-prefix recovery authority. Configured extensions
must rebuild together; earlier peers cannot silently ignore the new variants.
Historical generic failures retain explicit-only recovery. Journal framing is
unchanged; older binaries cannot replay new variant-bearing records.

Protocol 11.0 introduces typed exhausted-transient standalone compaction
failure variants with future-inference recovery authority. Configured
extensions require compatible rebuilds; no historical failure is reclassified.

Protocol 10.4 adds optional typed CLI-origin reply policy to recipient message
facts and a directed local CLI message request/result. The request is sent only
after exact-session UI admission advertises 10.4 or newer; older harnesses fail
locally without delivery. Older extensions ignore the optional receive metadata
and retain ordinary message observation. CLI connections create no configured
extension, sender session, or peer callback handshake. Historical facts without
the field retain their previous meaning. See
[SPEC-agent-message-delivery](SPEC-agent-message-delivery.md).

Protocol 10.3 adds optional display-only `error_category` to provider terminal
reports and canonical terminals. Older peers ignore the field; omission and
future unknown category values degrade to unclassified diagnostics. The existing
failure, retry, recovery, fallback, watch, and compaction-record semantics remain
unchanged.

Protocol 10.2 adds extension-scoped optional-secret absence metadata to
Configure. Omission preserves strict missing-reference handling; older
extensions ignore the field and retain their previous behavior. No credential
values, discovery authority, or handshake phase are added. See
[SPEC-extension-secret-storage](SPEC-extension-secret-storage.md).

Protocol 10.1 adds User-scope, reporter-file-only locked papercut snapshot
reading and conditional archival. An optional Configure revision advertisement
lets an updated utility extension refuse all three history operations locally
before sending RPC to a harness older than 10.1 (or one that omits its
revision). Its reporter, timers and other tools keep working. Older extensions
ignore the extra Configure field and keep working with an updated harness.
No new handshake phase or durable event is introduced.

Protocol 10.0 adds per-agent workdir discovery refresh and installed
acknowledgements. The shell's committed setter waits for the acknowledgement;
an older harness cannot answer it, so silent omission would hang rather than
degrade. Configured extensions must rebuild together and major skew is rejected
before Configure/Ready. The UI and cooperative cross-harness exceptions below
remain unchanged. SDK proto/client 0.8 reflects the source-incompatible public
DTO additions; this does not change journal physical-format versions.

Protocol 9.0 adds directed receiver resolution for configured message bridges.
An older harness cannot answer the operation and there is no silent-ignore
fallback. Configured extensions must rebuild together; unchanged bridges gain no
automatic reception merely by rebuilding. See
[SPEC-bridge-receiver-designation](SPEC-bridge-receiver-designation.md).

Protocol 8.1 admits upload-only Artifact RPC on the existing authenticated UI
connection, including the owned initial stdio UI, which uses the same UI
admission route as attached sockets. A UI sends these operations only after
`SessionAccepted` advertises 8.1 or newer. Older/missing revision knowledge
preserves ordinary text interaction and produces a local unsupported-upload
failure, never an inline large-text fallback. There is no new connection,
handshake purpose, lifecycle participant, or journal schema.

Protocol 8.0 separates provider terminal observations from canonical terminal
facts. Canonical responses require harness-authored accepted/challenged
final-status authority; historical records without it fail decoding, with no
migration or default. Provider reports retain their prior payload shape and do
not carry this decision. The major boundary was explicitly chosen for this
compatibility break despite that report-shape separation: configured 7.x
extensions must update with the harness and are rejected before Configure/Ready.
UI and dedicated cross-harness message connections retain the best-effort skew
exceptions below. This does not change journal physical-format versions.
See [SPEC-provider-execution-reports-and-canonical-facts](SPEC-provider-execution-reports-and-canonical-facts.md).

Protocol 7.5 carries provider-hosted tool definitions in the shared directed
prewarm/cache-refresh prefix. Omission means no hosted tools; older peers can
omit or ignore the additive field and continue degraded operation without hosted
prefix fidelity. Exact hosted-prefix maintenance requires updated peers.

Protocol 7.4 adds independently optional current/total compaction activity counts
to existing transient updates. Older peers omit or ignore them and retain generic
compaction presentation; completion and persistence authority are unchanged.

Protocol 7.3 adds optional sampled context visibility to discovery candidates
and effective skills, and optional malformed-frontmatter diagnostics to complete
session and agent discovery snapshots. Missing metadata remains unrestricted;
the agent initialization projection also carries the complete frozen eligible
skill set for completion separately from advertised skills. Older omission of
that eligible set yields empty selected-agent completion, not session fallback;
older peers can ignore these fields and continue without role filtering or the
new warning transport. This is context selection, not an access-control boundary.
See [SPEC-session-discovery-declarations-and-readiness](SPEC-session-discovery-declarations-and-readiness.md).

Protocol 7.2 adds the transient `ui.agent_effort_select` request and the
optional `UiCreateAgent.effort_override` field. Older peers can continue all
other UI behavior but cannot apply the new per-agent effort control, so the
change uses a minor revision. A UI advertises or sends `:effort` only after
admission reports protocol 7.2 or newer; missing or older revision state produces
a local unsupported-control diagnostic instead of sending either wire shape.
Neither request changes durable agent identity or journal schemas.

Protocol 7.1 adds optional sender-configured notice text to the cross-harness
message and authentication RPCs, plus optional sender- and recipient-configured
notice snapshots to durable directional message facts. A mixed older peer may
ignore the sender notice while still delivering the message body; a newer
recipient can independently apply its local incoming notice. This workable
optional degradation requires a minor rather than major revision. Historical
records without notice fields retain the prior projection.
See [SPEC-agent-message-delivery](SPEC-agent-message-delivery.md).

Protocol 7.0 added the optional typed `MessageParty.sender_trust` qualification
to external-message reports and canonical facts. Protocol 7.x rejects
configured 6.x extensions before Configure/Ready. The
optional field itself would permit workable degraded operation with an older
harness that ignores it, and under the policy below that omission alone would
not require a major revision. Stored records without the optional field retain
the normal/default treatment.
See [SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md).

Protocol 6.0 adds the directed shared Artifact RPC. Configured peers must rebuild
together: a 5.x harness cannot answer a 6.0 client's new operations, and no
best-effort silent-ignore fallback is provided. Major-skew admission rejects
before Configure/Ready; the existing cooperative cross-harness messaging
exception below remains unchanged. See [SPEC-shared-blobs](SPEC-shared-blobs.md).

The explicit `{major, minor}` protocol revision covers the shared harness-peer
wire contract and extension-visible event schemas and behavior. It is independent
of Cargo, package, release, journal physical-format, and every other version.
Implementation-only changes do not bump it. Boundary changes bump the minor
revision when mixed versions can still operate in any workable best-effort or
degraded state. This includes additive optional fields that an older peer may
ignore, even when omission loses the new behavior. A boundary change bumps the
major revision and resets the minor revision to zero only when mixed versions
cannot work together even in such a degraded state. Uncertainty alone is not a
reason to choose a major revision; determine the concrete mixed-version behavior
before selecting the revision.

Protocol 5.0 removes the obsolete `tool.delegate_progress` event schema and adds
the closed `provider_attempt_timing` private capture class. Major skew rejection
prevents a 4.x peer from sending the formerly valid event or receiving the new
capture class through a decoder that cannot represent the compiled contract.
Configured extensions must be rebuilt or updated with the harness before
activation. UI and dedicated cross-harness message connections instead continue
best-effort with a visible warning because partial interactive access and simple
message delivery are preferable to deliberate rejection.

The prior Protocol 5.0 contract also rejected obsolete standalone-compaction
event shapes without another revision bump. Canonical compaction boundaries,
inference checkpoints, and standalone starts are harness-authored facts that
external peers cannot publish, and that revision's harness output remained decodable by
the matched Protocol 5.0 sidecars: complete ownership fields are additive to
their prior optional fields and every emitted trigger variant is already known.
This deliberate historical matched-version compatibility did not restore obsolete journal
decoding or promise that arbitrary older Protocol 5.0 payloads remain valid.

Protocol 4.2 deliberately permits ordinary minor-skew continuation: declaration
inspection support is an additive Hello field and runtime-default Configure
purpose is omitted. Only a collector that first verifies explicit support sends
the new inspection purpose and expects its distinct completion message.
See [SPEC-extension-declaration-inspection](SPEC-extension-declaration-inspection.md).

The initial revision is `1.0`. Its object-shaped wire value deliberately breaks
the former scalar-zero Hello field. Missing, malformed, and legacy scalar values
fail decoding; Tau provides no bootstrap legacy decoder or default.

## Admission

Every producer of the shared Hello message advertises the revision compiled into
`tau-proto`. The harness alone checks it during admission and before extension
configuration:

- equal revisions continue without a warning;
- equal majors with different minors continue best-effort in either direction.
  A harness-launched configured extension emits one concise visible warning for
  that connection;
- different majors reject configured extensions before configuration,
  declarations, subscriptions, or extension state initialization;
- UI connections continue across any revision skew and receive a directed visible
  warning after exact-session admission when applicable;
- dedicated cross-harness connections may complete diagnostic Hello admission
  across major skew. Both peers need protocol major 30
  before exchanging discovery, consent, selection or message requests.

The configured-extension diagnostic concisely identifies the peer and both
revisions. A major-skew diagnostic also says that the peer was rejected;
minor-skew admission is implied by its warning severity. The configured-extension
warning is live-only, remains replayable to late UI subscribers for the current
process, and does not enter a journal. Extension reconnection may warn again.
Admission adds no negotiation round trip, and Configure remains the first harness
response to an admitted configured extension.

This policy changes neither session-target validation nor capability, cleanup,
security, and connection-ownership semantics. Best-effort admission makes no
compatibility guarantee: actual wire decoding, transport, authentication, and
delivery failures remain failures. It does not version or migrate journals.

Canonical journals may record their creating writer's wire revision as
body-independent provenance. The opt-in selected-session startup reset described
in [SPEC-tau-harness-session-state](../crates/tau-harness/specs/SPEC-tau-harness-session-state.md)
uses an older wire major as a conservative discard trigger, not as a journal
format version or proof that replay would fail. It neither changes the wire
bump policy nor detects persistence-only changes within one wire major.

Socket UI admission additionally returns the harness revision in the existing
`SessionAccepted` acknowledgement. Protocol 4.0 acknowledgements omit the
optional field; newer UIs treat absence as lacking later UI controls. This
allows a newer UI to withhold an additive request from an older harness while
UIs continue best-effort against a differently versioned harness without another
negotiation round trip. The harness sends a directed warning after the
acknowledgement for version-skewed UI connections. Configured extensions still
receive Configure as their first harness response.
