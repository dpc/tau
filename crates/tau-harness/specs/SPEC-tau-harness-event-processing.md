# SPEC-tau-harness-event-processing: Event Processing

## Record justification

Publication spans harness intake, admission and activation staging, interception,
debug logging, semantic stores, broadcast, replay, and downstream consumers, so no
single module owns the complete commit and persistence contract.

Durable semantic facts cross persistence admission before EventLog, debug JSONL,
subscriptions, reactions, and continuation mutation. `Full`, unavailable, stale,
or staging failures leave those consumers unchanged. Worker I/O follows
acceptance; retryable failures retain the FIFO head, and rejected
`ShellCommandFinished` facts receive no substitute canonical broadcast.

For changes to event persistence, sequencing authority, replay, or logging
behavior, follow the approval requirements in
[GATE-persistence-and-extension-interface-change-approval](../../../specs/GATE-persistence-and-extension-interface-change-approval.md).

## Saved-agent unload

For idle retirement, the harness uses the operator unload reservation and
rollback path without a requester or RPC reply. After processing due work, it
checks one candidate at an empty receive cut. If it defers history validation,
it rechecks the exact incarnation, append cut, and inactivity once validation
finishes. Each reservation waits for the prior writer to release. A rejected
candidate must complete a fresh grace period.

Saved-agent unload preflight atomically installs a runtime-only reservation and
terminating barrier. The existing immutable `session.agent_unloaded` then
resolves through ordinary publication and may remain parked in interception
while the reservation rejects new work. Semantic rejection restores the prior
live admission state. Successful semantic admission performs the existing
global provider-cache refresh invalidation, then synchronous membership and
route retirement, before the harness sends `unloaded`.

## Event sequencing, interception, and persistence

[SPEC-peer-event-publication](../../../specs/SPEC-peer-event-publication.md)
governs publication metadata; event-family exclusions and persistence exceptions
remain independent.

All ordinary event publication should flow through the central publish path:
`enqueue_publish` runs interceptors in priority order, `commit_event` stamps a
single runtime sequence/timestamp, queues debug records, writes event-log
records, persists
eligible semantic facts, and broadcasts delivery frames. Direct calls to
`commit_event` are reserved for code that has already resolved interception.
Extension prompt-fragment projection runs only after this ordinary commit.

Live output uses one process-local logical stream governed by
[GATE-runtime-live-event-log-cursors](../../../specs/GATE-runtime-live-event-log-cursors.md).
Routing freezes eligible connection generations when it admits each frame.
Each writer follows the stream from its own runtime cursor and advances only
after successful encoding, write, flush, and downlink metering; retirement
releases that generation's remaining obligations. The stream prunes only
through the lowest active cursor. Replay establishes a live-tail barrier before
catch-up output and releases the follower after the replay-complete boundary.
Runtime positions neither enter semantic journals nor appear on the wire.

`tau_harness::commit_timing` traces each accepted non-message commit's exact
monotonic microsecond total plus debug-log, semantic-persistence, bus-enqueue,
post-commit, and residual/unattributed phases. It carries only event name,
terminal result class, and durations. Cycles over 500 milliseconds emit the
same fields at warning level. This operational tracing never enters
`events.jsonl`, changes commit ordering, or affects persistence/publication.

`tau_harness::prompt_acceptance` additionally follows one authenticated,
immediately dispatched Human UI prompt through interception and publication
admission. It owns exactly one content-free, process-local terminal observation;
queued, replayed, internal, and non-UI work does not create that owner. Its
terminal does not alter protocol, persistence, replay, watcher behavior,
extension interfaces, or publication authority. See the [operator-facing fixed
schema and phase meanings](../../../crates/tau-skills/self-knowledge/tau-self-knowledge-debugging.md#interactive-prompt-latency-traces).

Eligible debug JSONL observations serialize one complete line and attempt
immediate admission to the process-wide bounded writer queue. File locking,
opening, EOF lookup, append, flush, and rollback run only on the detached writer
thread and never gate semantic persistence, publication, lifecycle, or process
exit. Queue contention or capacity exhaustion drops only that diagnostic line.

Debug JSONL uses the same fixed, content-free prompt summary for
`agent.prompt_created` and finite `agent.provider_attempt_execute_requested`
prompts, including in interception replies. Canonical and raw failed-attempt
projections retain typed accounting, category, and retry fields but omit error
text, `provider_response_id`, and the backend URL. Durable failure facts and live
status retain bounded detail; this debug projection does not change their
authority.

When lifecycle teardown destructively cancels an intercepted publication, the
harness temporarily skips that interceptor registration until it consumes the
single outstanding stale reply. This preserves the extension connection and
registration while preventing an uncorrelated old reply from applying to a
later publication. Replacement registration is accepted while suspended, no
timeout applies, exactly one reply is consumed without action, and disconnect
clears the suspension; normal interception resumes after reply consumption or a
new connection.
Deferred publications removed by teardown run the same
reservation, ACK, and ephemeral-marker cleanup as an interceptor Drop.
Configured-extension frames retain their immutable admitted session and
connection generation through pre-Ready and global activation staging.
Session-bound semantic consumers reject any frame whose captured session or
connection no longer matches. Process-global tool, prompt-fragment,
provider-model, and provider-quota consumers still require the captured
connection and configured extension instance to remain exact.
The following contracts specify post-commit consumers and exclude their raw
events from semantic persistence for either caller-supplied `persist` value:

- [SPEC-prompt-fragment-declarations-and-projection](../../../specs/SPEC-prompt-fragment-declarations-and-projection.md)
- [SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md)
- [SPEC-per-agent-context-declarations-and-readiness](../../../specs/SPEC-per-agent-context-declarations-and-readiness.md)
- [SPEC-internal-prompt-submit-requests](../../../specs/SPEC-internal-prompt-submit-requests.md)
- [SPEC-start-agent-requests](../../../specs/SPEC-start-agent-requests.md)
- [SPEC-terminal-output-side-effect-events](../../../specs/SPEC-terminal-output-side-effect-events.md)
- [SPEC-custom-extension-events](../../../specs/SPEC-custom-extension-events.md)
- [SPEC-ui-prompt-draft-and-focus-events](../../../specs/SPEC-ui-prompt-draft-and-focus-events.md)

User-shell execution and completion use opaque custom events with generic
publisher and privacy metadata. No shell-specific consumer runs after commit.
The separately requested generic passive-context append uses ordinary
publication; see
[SPEC-extension-owned-shell-interaction](../../../specs/SPEC-extension-owned-shell-interaction.md)
and [SPEC-passive-extension-context](../../../specs/SPEC-passive-extension-context.md).
Tool/Core ambient-indicator declarations likewise cross ordinary interception
and commit before current-generation and live-agent revalidation updates the
harness-owned transient per-source contribution. They never enter semantic
history or replay.
The harness handles dedicated configured-extension notice requests inline,
converting them to harness-authored `harness.notice` events with
`kind = "extension.notice"`. The request carries only message and level;
the harness caps critical to warning and fixes source, kind,
`purpose = diagnostic`, and live-only publication. The resulting event uses ordinary
interception, commit, and live broadcast but never semantic persistence or
replay. Debug JSONL and protocol metering retain the raw
`message.extension_notice_request` input separately from the published
event. See
[SPEC-extension-notice-requests](../../../specs/SPEC-extension-notice-requests.md).

Interceptors are local privileged extensions. They can inspect, modify, or drop
most matching events before commit. The harness protects selected facts as
must-pass and immutable because live state, durable resume state, and transcript
routing must agree. Fully immutable facts include session lifecycle facts,
session membership facts, `agent.started`, harness-owned agent message
projections, terminal tool completion facts (`tool.result`,
`tool.result_display`, `tool.error`,
`provider.tool_result`, `provider.tool_error`, `tool.cancelled`,
`tool.background_result`, `tool.background_result_display`, and
`tool.background_error`), and selected response
closure facts such as `provider.response_finished`. Prompt text facts are
must-pass, but only their routing keys are generally immutable: interceptors
may rewrite text on the sanctioned prompt-text events without changing agent
id, message class, or originator. A submitted or steered prompt tagged
`internal_kind=context_size_alert` or `background_tool_completion` additionally
protects its tag and text so durable history retains the exact harness-authored
alert or lifecycle notice. Mandatory `harness.notice` alerts (and critical
notices regardless of purpose) are replayable,
published with a call-site `must_pass` override, and protected from interceptor
rewrite/drop.

A connected interceptor may intentionally leave an intercept request
unanswered and thereby stall that publication plus every globally serialized
publication behind it indefinitely. The harness deliberately applies no
timeout, admission budget, lag quarantine/disconnect, rejection, or
backpressure policy to `pending_intercept` or `deferred_publishes`. Deferred
publications retain their full events while stalled and can therefore consume
memory without bound. This is an accepted consequence of granting trusted
interceptors authority to stop publication pending an explicit decision.
Generic passive-context facts are immutable but droppable. Their correlated
result reports actual commit or failure; transient endpoint observations and
transcript publication are independent, not an atomic operation.

Committed harness-owned agent-message projections are their owning
transcript's sole payload occurrence. Their post-commit reaction may install a
runtime-only sequence wake but never submits or steers a second payload prompt.
Sequence-aware fold placement, provider rendering, replay, and acknowledgement
are specified by
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

`tool.request` and `tool.started` are eligible session-scoped execution restore
facts. Publications with `persist=true` enter each session's
`restore-events.cbor` stream (or the
equivalent in-memory stream for ephemeral sessions), replayed only to peers that
request matching `historical_selectors`, and deliberately kept out of agent
transcript logs. Live tool execution remains driven only by non-replay
`tool.started` deliveries.
For peer-authored requests, generic Emit preserves the supplied `persist`
value. Only requests with `persist=true` enter the restore stream, where their source
is the stable configured publisher name rather than the run-local connection.
The live committed peer envelope alone invokes correlation and routing;
historical delivery never does. The complete peer request flow is
[SPEC-tool-requests-and-routing](../../../specs/SPEC-tool-requests-and-routing.md).

Agent-journal catch-up delivers subscriber-selected durable events without a
shared transcript eligibility allowlist, on both initial subscription and later
agent load. Configured extensions may select lifecycle and runtime-observation
facts as well as transcript content. These replay-marked deliveries do not
execute the original reactions. Existing payload projections still apply.
Folded metadata snapshots precede selected journal mutations, including old
values and unsets; a snapshot is not a promise that subsequent history contains
only current values. UI consumers own their historical versus live selection
and reconstruction rather than relying on the harness to hide irrelevant facts.

## Client event boundary

Configured message bridges can request a current publisher-scoped scheduler
snapshot without publishing an event. Request scope is the exact current
session/generation and recipient; responses go only to that configured connection.
The read may overtake intercepted publication, so an empty snapshot cannot settle
an unresolved acceptance attempt. The harness does not load a journal, replay, or dispatch to a model to answer it.
The contract is
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md#current-scheduler-pending-reconciliation).

UI clients are local UI/control peers, not providers. Client `emit` intake must
preserve provider ownership by routing provider-category events through the
extension/provider event path, where provider-source and prompt-owner validation
still apply. Non-provider client events are partitioned into harness-owned UI
commands, per-agent metadata set/unset requests, and a narrow fallback allowlist.
UI command handlers keep their existing keep-going result at the dispatch-helper
boundary; the outer client-message layer remains responsible for connection
lifetime. Metadata requests use exact attached-socket-UI authority, commit before
validation, and produce separate harness-authored canonical facts; fallback
publication is limited to explicitly allowed UI/live events. Prompt-draft, focus,
and extension-owned custom events use exact attached-UI authority rather
than fallback and preserve the explicit persistence override or event default.
Metadata request replacements preserve correlation identity where applicable,
then commit and validate downstream.
Tool lifecycle/terminal facts and harness-owned lifecycle,
membership, transcript, and status facts must not be accepted through client
fallback.

`UiPromptSubmitted.delivery_delay` uses the original decoded-frame receipt in
both startup and runtime socket paths. Authenticated visible user input uses
the configured user-prompt policy when advice is omitted; non-visible internal
UI input defaults to pull-only. Exact `Duration::MAX` is pull-only; all other
supplied durations replace the default. The harness resolves advice before asynchronous
user-interaction admission and retains it in the pending prompt, including retries.
Overflow rejects before interaction or prompt admission. An already-due prompt
keeps the immediate dispatch path; idle agents cannot bypass future advice.
Passive canonical prompt facts have no inference activation on replay.

Configured Tool/Core/Provider peers publish terminal outcomes only as transient
`tool.result_reported`, `tool.error_reported`, or
`tool.cancelled_reported` observations. They commit through ordinary
interception before the downstream consumer validates the captured exact route
and live configured generation. Canonical terminal/provider/background
projections use the harness source and retain the immutable must-pass policy
described above. Reports and raw renderer result/error projections do not enter
semantic history; provider and cancellation/background facts retain their
existing persistence and replay behavior. See
[SPEC-terminal-tool-reports-and-canonical-outcomes](../../../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md).
Provider reports authorize only its own routed ordinary calls, not shell work
or generic tool registration.

UI debug/status commands that inspect local transport counters are direct live
responses to the requesting UI, not ordinary publish/replay traffic. Extension
protocol-I/O stats are exposed only through the flat
`ui_debug_event_stats_request` input message from an attached socket UI, answered
with a directed non-persisted notice, and must not add debug JSONL, subscriptions,
interception, or synthetic replay events. Authority uses the exact
`is_attached_socket_ui` classification: the harness assigned UI kind, socket
origin, and no dedicated external-message-peer role. Every unauthorized
non-extension client receives exactly one requester-directed, content-free
`ui.command_error`; configured extensions are silently denied without a response,
warning, or disconnection.

UI shutdown is a payload-free `ui_shutdown_request` input message. During
startup it records a pending shutdown; during the runtime serve loop it requests
unconditional harness shutdown. The loop then follows the same canonical shutdown path as a
termination signal: it retires admission, publishes the harness-authored
`session.shutdown` fact, disconnects all attached UIs and extensions, settles
semantic persistence, and cleans owned runtime discovery artifacts. The request
does not enter publication,
interception, subscriptions, semantic persistence, or replay. It remains
visible as a point-to-point input frame in local debug JSONL and is metered as
`message.ui_shutdown_request`.

Ordinary UI quit and explicit detach use `ui_quit_request`, with the same exact
attached-socket-UI authority and non-publication boundary. The harness clears
automatic shutdown before acknowledging an explicit detach, then releases the
requester's lifetime participation. `ui_quit_result` reports `detached` or
`terminating`; the latter means shutdown was selected, not completed. Concurrent
quits serialize this decision without waiting for socket EOF, and a selected
shutdown cannot be reversed. The flag is daemon-local and never restored from
history. New immediately-UI-attached launches enable it; ordinary reconnects do
not. Unexpected final-UI loss follows the same policy. Startup detach uses the
same authority and permits the acknowledged UI to leave during initialization.
Unacknowledged initial UI loss remains a startup failure.
`ui_quit_disposition_changed` is a directed, non-published current-state
projection for each participating attached UI's own ordinary quit. The harness
derives every recipient's `detached` or `terminating` value from the same
classification used by execution, but recomputes it when accepting a quit.
It sends the projection after initial or runtime UI admission and after a
participating UI arrives, leaves, becomes an acknowledged quitter, or clears
automatic shutdown through detach. Pending admission, probes, dedicated external
peers, and acknowledged quitters receive no projection.

After the terminal commits, all attached UI writers receive one concurrent
100-millisecond best-effort delivery grace. Tau then cancels their socket I/O
and continues cleanup, so a paused or non-reading UI cannot block shutdown.
Generic initial-UI transports have no cancellation primitive, but their close
workers still stop waiting at the same deadline.

Shutdown authority uses the exact `is_attached_socket_ui` classification.
Other client origins and configured extensions are silently denied under the
same phase-validation, metering, and activation-staging rules as detach.

UI tree inspection is a flat `ui_tree_request` input message from an attached
socket UI. The harness preserves the existing session/agent validation, prompt
anchor ordering, selected-head markers, and diagnostic text. It presents prompt
previews under the exact terminal-inert encoding contract in
[SPEC-tau-harness-session-state](SPEC-tau-harness-session-state.md), then
returns exactly one requester-directed multiline `harness.notice` with the
existing lines in their existing order. Neither the request nor result enters
publication, interception, subscriptions, semantic persistence, or replay. The
request remains visible in local debug JSONL and is metered as
`message.ui_tree_request`.

Tree authority uses the same exact `is_attached_socket_ui` classification.
Other client origins are silently denied so agent prompt previews cannot leak.
Configured extensions are silently denied after normal phase validation and
metering but before activation staging; illegal-phase requests retain normal
protocol-failure behavior.

## Harness-owned tool-call id scoping

The harness-owned `wait` and `cancel` tools treat explicit `tool_call_id`
arguments as scoped to the calling conversation. Exact `wait` requests must check
that the target call is owned by the waiting conversation before duplicate-wait,
queued-input preemption, or stored-result handling. `cancel` requests must check
that the target call is owned by the cancelling conversation before consulting
duplicate-cancel or completed-call state and before publishing
`tool.cancel_request`. Cross-owner probes use the same unknown-id behavior as
absent calls so tool-call existence, completion state, and already-cancelled
state do not leak across agents.

When activating input preempts an exact or bare background wait, the successful
ToolResult uses the HTTP-like `tau_internal`, `wait_outcome`, `wait_reason`, and
`wait_mode` headers specified by
[SPEC-tau-harness-activating-input-wait](SPEC-tau-harness-activating-input-wait.md).
This provider-visible typing does not change the canonical wait settlement,
event schema, observation linkage, queue ordering, or once-only completion
ownership.

Runtime notification deadlines are process-monotonic and generation-scoped.
The event loop processes due notification readiness before an equal
activating-input timeout, then background/tool deadlines and lower-priority
operational deadlines. It drains a bounded cohort before returning to ingress.
Unload and final shutdown discard the runtime schedules; no
deadline metadata is persisted.

## Lifecycle events

Harness lifecycle events such as session start/shutdown and extension status are
normal events unless specifically marked must-pass/immutable. Session lifecycle
facts are protected because extensions and context providers use them to set up
or tear down per-session state. Extension lifecycle/status events are runtime
observability facts and may be intercepted like other non-protected events unless
call-site policy says otherwise.

## Provider response update routing

Configured Provider peers submit transient provider execution `_reported` events through
generic Emit. Reports commit before the harness validates the captured current
generation and prompt/retry correlation. Canonical provider facts and directed retry
outcomes use harness source; reports remain outside semantic history for either supplied
`persist` value. Full terminal alternatives and the intentionally non-transactional
report-to-canonical boundary are specified by
[SPEC-provider-execution-reports-and-canonical-facts](../../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).

The harness treats canonical `provider.response_updated` as non-durable live
progress. After the corresponding report commits, it validates that the captured
Provider source owns the in-flight prompt, overwrites `agent_id` from harness
prompt ownership, enriches best-effort compaction metadata, and publishes the
canonical public update. Displayable deltas, status, compaction, and content-free
`response_stats` are all public provider-owned transient fields. Stats-only
reports are valid and must produce canonical updates so UIs can render response
liveness directly.

## Subscription and replay exposure

Event subscriptions are also a data-exposure and resource boundary. Peers should
subscribe to exact event names by default so new protocol events do not
silently expand live delivery, replay catch-up, high-volume traffic, or access to
sensitive/contentful payloads. Prefix/category subscriptions should be reserved
for intentionally generic observers that truly need the entire category; changes
to subscribers must consider replay behavior, payload size/frequency, and whether
the selected events carry prompt, tool, provider, or extension-provided content.
Historical selectors are a separate exposure decision from live selectors:
replayed `tool.request` and `tool.started` facts can include tool arguments and
must only be requested by restore code that needs them. Live execution handlers
must remain live-only and must not run from replayed delivery envelopes.
Catch-up snapshot selection, replay markers, and live-delivery barriers follow
[SPEC-tau-proto-session-events](../../tau-proto/specs/SPEC-tau-proto-session-events.md#subscription-replay-protocol).
Ephemeral session stores keep restore facts only in same-daemon memory.
A journal-backed writer recovers restore facts under the session lock by
truncating only an incomplete EOF frame;
a complete invalid frame fails closed unchanged before append. Read-only
historical replay remains strict.

## Interceptor confidentiality

Interceptors are privileged local extensions. They can see, modify, or drop most
events they subscribe to before those events commit. Must-pass and immutable
checks protect selected harness-owned facts from integrity loss, but they are not
confidentiality boundaries: do not expose sensitive event streams to interceptors
you do not trust.

## Navigation-mode writes

The event loop consumes `ui.set_agent_navigation_mode` only from UI intake and
serializes accepted absolute writes, so the last accepted write wins. It also
authenticates visible human `ui.prompt_submitted` intake and, after target/skill
validation and ordinary `agent.user_interaction_recorded` publication commits,
advances interaction ordering and applies an implicit absolute `active` write
with fresh complete stats before queue or dispatch. A newer accepted explicit
navigation write suppresses that delayed implicit write. The implicit write
emits no explicit-navigation result.

Parked interaction publication leaves navigation and prompt admission pending.
Publication rejection leaves them unapplied and sends the existing UI failure.
Accepted cancellation of active work rejects every still-unaccepted input for
that agent with requester-directed failure; other agents are unaffected. Idle
cancellation retains its no-active-turn rejection. Agent teardown and session
shutdown reject associated pending inputs, never execute them during draining.
After interaction commit, prompt processing retains its separate ordinary
lifecycle. Replay cannot execute the runtime-only admission owner.
For ordinary messages on a peer connection, the receiving harness selects an
eligible, loaded recipient and leaves its navigation mode unchanged.

Rejected, internal, extension-originated, stale, unloaded, unavailable, or
terminating targets do not mutate navigation. Later prompt queue dispatch,
steering, prompt interception completion, and replay do not reapply the write. Extensions cannot
mutate this state. Harness-authored `agent.stats_updated` snapshots are must-pass
and immutable because they carry the complete shared classification.

Those transient snapshots also carry the loaded agent's estimated
equivalent API cost. The harness prices each accepted provider usage record
incrementally with that record's provider-qualified serving model, conservatively
treats missing cached-token detail as uncached input, and saturates fixed-point
accumulation. Ordinary estimates reset on restart. On Resume and
sequence-continuing Initial/New, the harness rebuilds costs from authorized,
committed standalone accounting facts and authenticated creator edges for the
same session, including those of unloaded durable members. Restore uses the
committed increments without repricing historical usage; see
[SPEC-provider-execution-reports-and-canonical-facts](../../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).

## Directed agent-roster reads

The harness grants no UI authority to a local socket before accepting its
first `Hello`, which fixes the socket's role for the life of the connection.
Non-UI sockets cannot gain UI controls. A dedicated runtime probe can call
`get_current_session` and disconnect, but has no other controls.
`get_current_session` returns the event loop's in-memory current session ID
and canonical startup project root directly to the requesting attached UI or
runtime probe. Runtime files locate the socket but supply neither field. See
[SPEC-tau-proto-session-events](../../tau-proto/specs/SPEC-tau-proto-session-events.md).

Only attached UIs, including in-memory UI fixtures, can call
`get_session_agent_list`. The harness correlates the result with the request
and sends it only to the requester, bypassing event publication, interception,
persistence, subscriptions, and replay. The serialized event loop reads
membership, runtime state, and navigation state at one point, though the
result may become stale as soon as it arrives.
