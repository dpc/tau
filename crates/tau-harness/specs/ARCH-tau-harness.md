# ARCH-tau-harness: tau-harness architecture

The harness loop serializes named socket discovery, acceptance, credit and
teardown by connection generation. Writers alternate directed socket deliveries
from bounded per-writer queues with ordinary live output. Directed socket
deliveries take no shared cursor positions. The broker treats descriptors and
bytes as opaque.

For bearer sockets, the same graph ties each control and stream to its exact
configured connection. The harness checks local publish and connect grants
before dispatch. The lease monitor runs cancellable IPC tasks and tags the
private commands it returns with a unique setup serial. Retirement aborts
the tasks and invalidates queued results. Only the sharing worker resolves
local and remote bearers.
See [SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md).

Configured message bridges resolve ordinary receiving agents through a private
current-session operation, separate from UI roster access and cooperative peer
pool selection. Immutable retained creation facts supply role and age; receiving
purpose is durable creation metadata, while designation remains extension-owned.
See [SPEC-bridge-receiver-designation](../../../specs/SPEC-bridge-receiver-designation.md).

Shared original-byte blobs form a separate persistent domain, not extension
data or semantic journal persistence. Configured-extension admission captures
instance/session authority; authenticated UI admission separately allows
uploads, known-key reads and bounded whole-store discovery with its exact Hello
session/generation and existing connection owner. Extensions cannot enumerate.
A bounded worker owns session storage I/O. For roots with sharing enabled,
the session worker sends confirmed Open and Stat misses to a shared leased
Iroh worker. The Iroh worker serves local snapshots and publishes verified
copies under the same CAS coordination. After a fetch, the session worker
retries the request locally once and returns directed non-event completions. Immutable digest objects and explicit
last-new-put metadata survive session deletion; independent startup retention
skips active cross-process-coordinated reads. Memory-only admission and cleanup
never access the domain. See [SPEC-shared-blobs](../../../specs/SPEC-shared-blobs.md).

The blob store preserves legacy transcript roots and protected aliases through
whole-history deletion. New image references point to ordinary, unpinned objects.

Tool-result intake captures harness storage policy before dispatch and verifies
references through the same eight-operation worker as Blob RPC. Actual media
checks precede admission under scoped Agent deletion exclusion. Completion
revalidates exact call, source, session, runtime incarnation and persistence
lease before normal immutable terminal publication.
Committed cancellation settles this harness-owned phase without relying on a
producer that has already finished. Canonical backpressure retains the verified
terminal without repeating I/O. Generic standalone replacement windows share
this worker after closed-round, boundary and batch-size validation. Before
publication, the worker checks each typed image occurrence against its bytes.
References need not match prior source images. Completion rechecks the captured transaction,
attempt and source/lease ownership before ordinary cancellation, branch and
canonical-boundary handling. Ordinary provider terminals still cannot inject tool
results, and opaque provider payloads are not scanned for references. Production
dispatch selects Blob only for authorized image calls with a durable session,
persistent agent and current scoped persistence authority. Other invocations stay
Inline. Cleanup notices omit digest-bearing paths.

The attached-socket operator path can unload one saved agent without deleting
history. The harness classifies only committed in-memory membership, rejects
targets with accepted work, reserves the exact runtime by marking it
terminating, and publishes the ordinary `session.agent_unloaded` fact. Semantic
admission failure rolls the reservation back; commit retires the route before
the directed success result.

Tau evaluates diagnostic logging and `tracing` sink I/O under
[ARCH-logging-io-analysis](../../../specs/ARCH-logging-io-analysis.md),
not as functional protocol, lifecycle, or publication I/O. This exception does
not include extension stderr draining or any other application-level I/O.

## Semantic persistence lifecycle

A fixed-session serve bootstrap begins only after extension/session readiness,
runtime discovery metadata publication, and listener forwarding. The harness
checks loaded agents' legacy sequence-zero markers and canonical-main bootstrap
admission metadata before reading the source. The harness registers an unseen ID
as runtime authority, then an internal worker attaches through the
authenticated socket UI and sends `UiCreateAgent`. Only that private correlation
selects the canonical main resolver; ordinary public creation remains ordinary.
Mainless bootstrap retains its sequence-zero marker. Canonical-main bootstrap
waits for main membership, publishes reserved non-inheritable per-generation
admission metadata, then separately publishes the visible interaction and admits
the prompt. The publication owner retains the prompt only in live memory.
The worker exits after `Created` plus `Queued`, without waiting for output. Once
the marker commits, the harness skips that ID on restart, even after an
indeterminate failure. This provides at-most-once admission, not exactly-once
model execution.

One Harness-owned `SemanticPersistenceOwner` prepares every durable agent,
ordinary-session, and restore stream for the daemon's immutable session. Startup
prepares `New` or strict `Resume` authority before exposing runtime state. Final
shutdown closes the complete lease set under one deadline; failure fail-stops
persistence rather than forging a second owner.

Before canonical publication, the producer admits the semantic frame and
completes its exclusively owned incremental in-memory fold. Only successful
admission may advance EventLog/debug output, bus delivery, reactions, or
continuations.
Worker I/O follows one global FIFO and may finish before the producer fold;
the producer's staging reservation survives independently until that fold ends.
Rollback-safe failures retain the accepted head; uncertain rollback poisons that
generation. Restart therefore sees the longest valid durable prefix.

The owner wakes the central runtime loop when bounded worker failures arrive or
previously full capacity becomes available. The harness drains content-free
failure and capacity transitions into operational tracing, then retries exact
retained publication owners; ordinary runtime progress remains a fallback.
These wakes carry no semantic event or payload and do not strengthen the
asynchronous crash boundary.

Cold accepted-record caches use one off-loop history reader. Its eight permits
cover queued work, active reads, and unconsumed completions. A pending Subscribe
does not replace selectors or begin catch-up until its captured written prefixes
have been validated and merged with the current accepted suffix in one runtime
turn; existing live selectors remain active while it waits. Tree rendering and
navigation use the resident tree’s prompt index even after the cache evicts
written history records. A rewind therefore enters publication before later
input from the same UI. Retained request suffixes share a
64 MiB encoded-byte and 4096-record budget, counting duplicate request pins;
whole cold journals are outside this suffix budget. Overload and cancellation
release logical pins immediately, but canceled physical work retains its permit
until completion. Revoked or unavailable read authority rejects the request
without changing independent persistence-failure handling. There is no automatic
retry. Unexpected journal read or
validation errors terminate the session rather than producing empty history.
Complete-written prefixes become evictable only after successful session
initialization and the agent's independent preparation, load-reaction and
current discovery consumers finish. Ending one owner does not release another;
stale initialization results cannot release a newer owner's protection.
Written-frontier progress sweeps eligible caches without reading journals.
Cold agent reloads share bounded reader admission and keep discovery gated
until their exact pending initialization can publish membership with history
resident. Unload cancels that continuation without revoking the retained tree
or persistence lease. Trees, exact live-query facts and accepted-unwritten
suffixes remain authoritative throughout.

One-shot daemon and CLI clients wait for successful replay handoff before
submitting work whose replies require the new live subscription. Interactive
input preserves unsent text and staged options while admission is pending or
failed; success permits an explicit later submission, never automatic retry.

Live delivery uses one process-local logical stream with runtime-only positions.
The event bus freezes selector, visibility, exclusion, and directed-route
eligibility as consumer generations when admitting a frame. Per-connection
writers follow independent cursors and shared retention prunes after every
active generation advances or retires; a stalled connected generation remains
eligible and can pin retention. Replay pauses its follower at a captured live
tail until the replay-complete boundary. This architecture is governed by
[GATE-runtime-live-event-log-cursors](../../../specs/GATE-runtime-live-event-log-cursors.md)
and does not change semantic journals or protocol envelopes.

A default-off process-local diagnostic recursively estimates the canonical live
suffix once per shared allocation and separately reports strong-owner and
pending-consumer fanout. It creates no protocol, cursor, journal, or replay
identity and does not alter pruning or delivery. Requested capacity is a
diagnostic projection estimate; kernel buffers and allocator/RSS ownership
remain explicitly unobservable. See
[`decoded-delivery-memory-measurement`](../../../docs/decoded-delivery-memory-measurement.md).

Fatal startup teardown closes an initial Unix-socket client's cursor after the
terminal `Disconnect` position. The harness gives the writer a finite grace to
complete that frame, then shuts down an independently owned socket handle so
blocked read or write I/O wakes and the cursor retires. Complete kernel-queued
frames remain readable before EOF; a slow client may instead observe EOF, reset,
a partial frame, or no terminal reason. Generic stdio and pipe writers do not
inherit this socket-specific cancellation guarantee and retain synchronous
drain behavior where the harness requests a terminal drain.
The same 100-ms asynchronous best-effort close applies after the harness has
already rejected a Unix-socket client during startup or runtime protocol
handling. This cutoff follows rejection only: ordinary connected consumers
remain eligible while stalled and are not expired for lag.
Initial UI authentication must complete within the fixed startup deadline. An
authenticated initial `Subscribe` decoded at or before the deadline succeeds
even when ingress handling runs later; late, silent, and unauthenticated clients
remain fail-closed. This process-local observation time never enters protocol,
logs, or persistence.

Overall harness shutdown closes every in-process extension transport and gives
all runners one shared cleanup grace to return normally on EOF. A runner that
ignores closure, deadlocks, or blocks on unrelated work is detached when that
grace expires, rather than force-cancelled. Detachment lets shutdown return but
can retain resources in embedded or reusable hosts. The harness moves a runner
handle to detached join-reaper ownership, so it can record a completed join
without blocking shutdown on final Rust teardown; process-backed extensions
retain their separate supervised signal-and-reap cleanup. See
[SPEC-tau-harness-extension-lifecycle](SPEC-tau-harness-extension-lifecycle.md#overall-harness-shutdown).

Pinned foreground startup selects exclusive exact-ID creation, strict
existing-state resume, or explicit create-or-existing service startup. Exclusive
creation atomically claims only an absent
session directory and never reuses or repairs any existing directory shape;
strict resume retains the canonical manifest, journal, and lock validation.
Create-or-existing uses that same atomic directory claim when absent and the
same strict validation when present; malformed, partial (including a torn
journal tail), symlinked, or locked state fails unchanged.
All modes install process-level SIGINT and SIGTERM handling
that wakes the central event loop. Coordinated shutdown retires listener
admission first, then shuts down harness connections and extensions, removes the
session-keyed runtime socket and lifetime claim, and returns normally to the supervisor. A second
SIGINT or SIGTERM restores that signal's default forced termination; it may
interrupt extension cleanup and runtime-file removal. Signal handlers perform no
semantic work themselves.

Harness storage policy is immutable for one process. Durable mode owns normal
session, agent, diagnostic, retention, and extension storage;
session-ephemeral mode suppresses only session-owned artifacts; memory-only
mode replaces both semantic stores with process-local stores and disables every
harness-managed persistent capability while preserving the ordinary event and
extension lifecycle. Only the unique session claim/socket may exist while a
memory-only daemon runs. Owned effective-prompt and tool-preview daemons combine
session-ephemeral mode with a process-local agent store so their one preview
agent cannot create durable state; provider and extension storage retain
ordinary session-ephemeral semantics. The system-prompt preview remains fully
memory-only. Normal durable and global session-ephemeral launches continue to
use the durable agent store.

The external-message, provider-model, provider-quota, provider-execution,
tool-lifecycle, tool-request, tool-progress, terminal-tool-outcome, passive-context, prompt-fragment,
session-discovery, per-agent-context, internal-prompt-request, start-agent-request,
terminal-output, custom-event, attached-UI-liveness, metadata-request, and
ambient-runtime-indicator slices
now use generic `Emit` publication, immutable authenticated
publisher snapshots, source-aware admission, and downstream processing as
required by
[SPEC-peer-event-publication](../../../specs/SPEC-peer-event-publication.md).
For correlated metadata sets, the harness tracks the requesting extension
connection through canonical interception so it can return pre-acceptance
refusals to that connection.
UI extension-counter inspection uses the dedicated
`ui_debug_event_stats_request` message with attached-socket-UI authority and a
directed, non-published notice result. Immediate-UI launches enable a process-local
last-UI-disconnection shutdown policy, guarded against firing before the first
authenticated UI. Headless launches leave it disabled. A directed
`ui_quit_request` releases the requesting UI's lifetime participation and returns
the authoritative disposition; explicit detach clears the policy before that
reply. The harness also sends every participating UI its own current ordinary-quit
projection when participation or policy changes; it derives this from the same
classification helper but recomputes the disposition when accepting a quit.
Reconnections cannot rearm the policy, and runtime probes or incomplete admission
never keep a session alive. Unconditional UI-requested shutdown uses the
payload-free `ui_shutdown_request` with the same attached-socket-UI authority;
it enters the same canonical lifecycle as signal or policy shutdown and does
not itself become an event. UI tree inspection uses `ui_tree_request` and
returns one requester-directed, non-published multiline notice.
The deadline loop uses `agent_idle_unload` to schedule retirement for completed
delegates. On cold restore, the harness starts a fresh grace period. Before it
reserves the shared saved-agent unload, it uses the existing history reader to
check whether the delegate qualifies for explicit reload.
The independent `session_idle_shutdown` startup setting defaults to disabled. When
enabled, the daemon shuts down through ordinary session teardown after the
configured period without accepted activity, in-flight agent work, or generic
extension-owned activity holds. These transient holds belong to authenticated
connection incarnations, survive UI detach, and disappear on owner disconnect;
the harness does not interpret their opaque operation IDs. See
[SPEC-extension-activity-leases](../../../specs/SPEC-extension-activity-leases.md).
Its
monotonic inactivity window starts fresh on process launch and after work
finishes; passive probes and housekeeping do not renew it. Scheduled timers
alone do not hold the daemon open: their extension-owned, process-local state
has the same lifetime as on other ordinary shutdown paths.
The directed `ui_retry_extension_request` similarly selects only tool/core
extensions disabled by exhausted automatic-restart budgets, resets a fresh
bounded cycle through the ordinary supervisor and Ready path, and returns
requester-directed feedback. It does not restart healthy, already-retrying, or
configuration-disabled peers, and never restores stale declarations.
Agent creation accepts `ui.create_agent` only from attached socket UIs and
returns its terminal admission result directly to the initiating connection
without publication. Admission ends when durable creation plus initial-prompt
preprocessing acceptance produces `Created { initial_prompt: Queued }`.
Subsequent preprocessing and prompt execution use the separate correlated
prompt lifecycle; pre-materialization failures publish transient
`agent.prompt_failed` terminals. See
[SPEC-ui-create-agent-admission](../../../specs/SPEC-ui-create-agent-admission.md).
Configured extensions use the dedicated `extension_notice_request`. The
harness creates a sanitized live-only `harness.notice` with
`kind = "extension.notice"` and sends it through ordinary interception and
broadcast. Extension-authored generic
`Emit(harness.notice)` remains denied. See
[SPEC-extension-notice-requests](../../../specs/SPEC-extension-notice-requests.md).
The general protocol-level authenticated publisher envelope and remaining peer
event families remain to be migrated.

Destructive cancellation after an interceptor request was delivered retains the
registration but suspends that connection from matching new publications until
exactly one stale reply is consumed without action. Registration replacement is
accepted during indefinite suspension; disconnect clears it and a new connection
starts unsuspended. See
[SPEC-tau-harness-event-processing](SPEC-tau-harness-event-processing.md).

Peer frames retain their immutable admitted session and connection generation
through activation staging. Session-bound observations and downstream semantics
must match that daemon session. Process-global tool, prompt-fragment, model, and
provider-quota state also requires exact live connection/instance checks.

Per-agent context registration, correlated values, discovery snapshots, and
readiness commit before the harness updates runtime prompt projections or releases
waits. Exact connection-generation plus session/agent/initialization checks
prevent stale publishers or old load attempts from mutating current state under
[SPEC-per-agent-context-declarations-and-readiness](../../../specs/SPEC-per-agent-context-declarations-and-readiness.md).
Internal-prompt requests commit before loaded-agent validation or internal
prompt submission, and stale publisher generations cannot submit work. The
harness stamps accepted canonical prompt facts from the authenticated configured
publisher rather than request payload provenance. See
[SPEC-internal-prompt-submit-requests](../../../specs/SPEC-internal-prompt-submit-requests.md).
Start-agent requests likewise commit before role/parent validation, duplicate
route rebinding, acceptance/result routing, or child creation. A bounded
event-loop-owned coordinator then advances each accepted start through ordinary
independently committed `StartAgentAccepted`, `AgentStarted`,
`SessionAgentLoaded`, `AgentPromptSubmitted`, and
`AgentInferenceDispatchStarted` facts. Each publication owns one committed or
rejected outcome; a post-accept rejection closes through the compact transient
`AgentStartFailed` terminal. Cold restore inspects the durable prefix but never
recreates the coordinator or dispatches an incomplete startup. See
[SPEC-start-agent-requests](../../../specs/SPEC-start-agent-requests.md).
Metadata set/unset requests commit before target and payload validation. Exact
live extension/UI checks prevent parked stale requests from publishing
harness-sourced durable canonical facts. See
[SPEC-agent-metadata-requests-and-canonical-facts](../../../specs/SPEC-agent-metadata-requests-and-canonical-facts.md).
Terminal-output events commit and broadcast before attached UIs act. They never
enter semantic replay, and replay-marked deliveries cannot repeat terminal side
effects. See
[SPEC-terminal-output-side-effect-events](../../../specs/SPEC-terminal-output-side-effect-events.md).
Custom extension-owned events likewise cross ordinary interception and commit
before direct live subscriber delivery. They have no harness semantic consumer
and never enter semantic replay. See
[SPEC-custom-extension-events](../../../specs/SPEC-custom-extension-events.md).
Prompt-draft and focus observations accept only attached socket UIs and cross
ordinary interception and commit before live subscribers react. They never enter
semantic replay. See
[SPEC-ui-prompt-draft-and-focus-events](../../../specs/SPEC-ui-prompt-draft-and-focus-events.md).

For changes to harness event logs/journals or interfaces with extensions, follow
the approval requirements in
[GATE-persistence-and-extension-interface-change-approval](../../../specs/GATE-persistence-and-extension-interface-change-approval.md).

Provider prompt materialization crosses the semantic-store and extension-route
boundary. For admission-capable providers, content-free `Prepared` credential
resolution and a single-slot `Ready` grant precede materialization. A durable
dispatch owner permits one content-free prompt-start append,
and only its write-complete post-commit continuation directs the transient full
request to the selected provider. The authority and crash cuts are governed by
[SPEC-provider-prompt-materialization-authority](../../../specs/SPEC-provider-prompt-materialization-authority.md).

The harness owns logical retry deadlines, manual claims, and shared cooldowns.
An authenticated finite failure commits `ProviderAttemptFailed` before scheduling
its reserved fresh successor. Ordinary retries rebuild current committed context
within the same episode and outer turn; standalone retries preserve the original
transaction and fixed cut. Cooldowns are scoped to the exact provider connection,
namespace and profile epoch; generation-bound successful probes cannot release
unrelated or newer evidence. Providers retain only credential preparation, private episode identity anchors,
bounded transport repair, and finite execution.
See [SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md).

The harness is the sole process-local owner of disabled-by-default Provider
cache refresh scheduling. Its retained prefix and keyed identity include ordinary
and provider-hosted tools with all selected options. It derives economic
eligibility only from current route policy, privacy, quota, price, and successful
read/write observations. It sends sensitive refresh and cancellation requests
only to the exact captured Provider route during a registered finite tool-batch
window, below real prompts, with bounded global and per-Provider admission.
Authenticated terminal reports release slots and derive content-free canonical
facts. Harness-owned provider cooldown and real prompt priority suppress work. The owner does
not retry failure, persist lifecycle state, or restore it after restart. See
[SPEC-provider-cache-refresh-lifecycle](../../../specs/SPEC-provider-cache-refresh-lifecycle.md).

Provider account quota is an ephemeral current-state cache. The harness accepts
it only when every effective model route in the provider namespace has one
unambiguous extension owner, and every binding names a route won by that owner.
Split namespace ownership fails closed rather than letting one account snapshot
erase another source's state. Ownership or model-route loss clears sensitive
windows and bindings; the harness retains and replays only an empty capability
snapshot until exit or an accepted replacement, keeping live and late clients
converged. A sequence tombstone permits a later full replacement from the
restored owner—including an unretired epoch rotated while authority was
absent—to recover without accepting sparse state out of context. Explicit
clears consume matching tombstones and retire their epoch. The harness validates
bounds plus epoch/sequence transitions and projects full snapshots to live and
late UI subscribers without rebasing observation clocks. It never enters
semantic session or agent history. See
[SPEC-provider-quota-pacing](../../../specs/SPEC-provider-quota-pacing.md).

Accepted nonempty merged quota also feeds a separate bounded, lossy filesystem
worker for startup alias hints. Private per-provider sidecars contain only
configured provider names and percentage/validity observations, not provider
authority or credentials. The worker replaces them atomically. They are advisory
inputs to config selection, never live quota, UI hydration, or journal replay. Empty bootstrap state and ordinary
teardown do not erase them. Memory-only harnesses omit this worker; write failure
or pressure cannot delay or reject canonical publication.

This component implements the harness-owned parts of [SPEC-agent-watch](../../../specs/SPEC-agent-watch.md), [SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md), and [ARCH-external-message-boundary](../../../specs/ARCH-external-message-boundary.md).
The harness owns runtime-only semantic work status for each loaded agent and
projects each current canonical phase/title through the complete transient
agent-stats snapshot as well as validated reports durably to current watchers.
The harness also owns the detailed transient turn-activity reducer. It combines
provider activity, prompt-frozen static tool categories, and the union of
configured Tool/Core ambient-indicator contributions without changing binary
runtime or outer-turn semantics.
The work-status guard challenges successful no-tool responses only while the agent's
current phase is Working. A Waiting, Done, or Blocked report accepted in the
current outer turn exempts the rest of the turn from final challenges, even if
the agent returns to Working.
The advisory for sustained tool work while non-working still applies.
This guard accepts successful no-tool finals from Unreported agents, including
after tool work or cold recovery, and leaves their phase unchanged. It replays
existing durable final-status dispositions unchanged.
The independent [CLI reply reminder](../../../specs/SPEC-agent-message-delivery.md#local-cli-messages)
shares the same challenge continuation. Challenged responses remain durable
assistant transcript entries; the harness withholds their watch, worker-result,
and detach projections.
An unresolved Working phase allows at most two challenges. Entering Working
resets that budget. Waiting, Done, or Blocked permits the next successful final
to project. A successful final that escapes the guard changes Working to
Unknown. Every accepted final projects only after its exact append commits.
Unsuccessful terminals change Working to Unknown without a challenge.
Activating-input wait timeouts remain successful scheduling results. The third
consecutive timeout without a status report or substantive tool admission adds
one bounded harness-authored advisory; later timeouts in that no-progress run
remain unadorned, and current Waiting suppresses the advisory entirely.

## Tool-surface and extension-instance ownership

The harness retains ordered tool text in a separate canonical source lane rather
than transient progress or another provider terminal. Prompt-frozen opt-in policy
identifies exact declarations. The lane retains accepted updates through
publication retry and holds the final terminal behind them; capture residency
lasts through deferred context placement. Foreground terminals absorb their
unexposed batches into one native result; a reserved background placeholder
keeps the envelope route even before commit. Native continuation fulfills only
the absorbed occurrence wakes before aggregate materialization; custody remains
until sibling closure. Incremental source input wakes idle agents without
interrupting active inference. Waits synchronize with receipts and may suppress
nonterminal wake causes without suppressing capture. See
[SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).

The harness assigns immutable per-instance tool-prefix envelopes through
Configure. Configured Tool/Core peers publish transient
`tool.*_declared` events; only a post-commit consumer validates replacements,
mutates the registry, and publishes protected harness-authored canonical
`tool.register` / `tool.unregister` state with configured instance provenance.
The harness owns final-name validation and deterministic startup collision
resolution. Extensions retain declaration and tool-specific semantic ownership.
Configured Provider peers may register only provider-scoped declarations and
withdraw their own tools, not declare generic tools or acquire shell authority.
The committed replacement must retain scope.
The exact flow is
[SPEC-tool-declarations-and-canonical-state](../../../specs/SPEC-tool-declarations-and-canonical-state.md).
Tool/Core/Provider peers likewise submit `tool.progress_reported` observations through
ordinary generic publication. Only the post-commit consumer validates the
captured live routed-call owner, then publishes protected harness-sourced
`tool.progress`. Background updates require a structured display; see
[SPEC-tool-progress-reports-and-canonical-facts](../../../specs/SPEC-tool-progress-reports-and-canonical-facts.md).
They submit terminal result, error, and cancellation reports through the same
generic commit boundary. After full-report interception and before commit,
the harness uses live `exec`
ownership to select aggregate captures, including optional split shell
streams. The post-commit consumer revalidates the captured live
generation and exact routed-call owner before applying existing terminal
processing and publishing protected harness-sourced terminal or provider facts.
Provider authority is limited to its own routed ordinary calls.
Successful provider and background facts then produce distinct payload-free UI
display events in both live and replay paths; see
[SPEC-terminal-tool-reports-and-canonical-outcomes](../../../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md).
Ownerless and harness-internal foreground errors use the same provider-first
post-commit reaction without acquiring journal ownership: their runtime
`provider.tool_error` commit precedes `tool.error`, wait/loop settlement,
accounting, and teardown cleanup.
User-shell execution and completion are endpoint-owned opaque protocols.
The harness transports them through ordinary custom-event publication with
authenticated publisher metadata and captured generic privacy scope; it has no
shell selector, command ownership, or report canonicalizer. A separate generic
passive-context append validates publisher, session, agent, bounds, and
publisher-scoped operation id, then reports the actual publication outcome.
See [SPEC-extension-owned-shell-interaction](../../../specs/SPEC-extension-owned-shell-interaction.md)
and [SPEC-passive-extension-context](../../../specs/SPEC-passive-extension-context.md).
Configured Provider/Tool/Core peers submit `tool.request` through generic
publication before routing. The post-commit consumer revalidates the captured
generation and call-id correlation, installs terminal ownership, and publishes
harness-sourced started or rejection/terminal facts. Caller-selected durable
requests retain stable configured publisher provenance but never rerun work on
replay; see
[SPEC-tool-requests-and-routing](../../../specs/SPEC-tool-requests-and-routing.md).

Debug JSONL has a deliberately separate runtime/I/O boundary. Harness event
handling redacts and serializes eligible observations, then attempts immediate
nonblocking admission to one lazy process-lifetime bounded FIFO. One detached
worker owns every append handle and performs directory/open work, per-line
`events.jsonl.lock` acquisition, exact-EOF append, flush, and rollback. Queue
accounting includes queued and in-flight line-plus-path bytes; overflow and
recoverable I/O omit diagnostics, while uncertain rollback poisons the singleton.
No harness lifecycle owns, drains, joins, or fsyncs this worker. Authoritative
CBOR journals use a separate bounded, non-droppable ordered persistence queue
and worker under
[SPEC-semantic-journal-writeback-durability](../../../specs/SPEC-semantic-journal-writeback-durability.md).
Startup runs one ordered detached retention worker. It finalizes previously
committed session and agent detaches, removes expired whole sessions, derives
surviving canonical session references with strict streaming journal scans and
incremental candidate refreshes, removes expired unreferenced agents, then
removes expired `events.jsonl` files and exact compressed provider
request/response or failed-attempt captures. Session and agent deletion are
disabled by default; diagnostics default to thirty days. The worker excludes
current or locked resources, symlinks, unrelated diagnostics, stderr logs, and
canonical journals from per-file diagnostic deletion. Manifest or journal I/O
uncertainty aborts agent deletion, as does any whole-session finalization or
cleanup failure. Session and agent recursive removal starts only after both
rename parents have synchronized the detached staging boundary; successful
recursive removal synchronizes the staging parent again.

Opaque Provider debug captures arrive through a dedicated non-event protocol
message with Provider-supplied session and closed prompt/operation attribution. The harness accepts
them only from the current authenticated Provider connection and a known
durable session, derives the configured-instance path itself, and queues exact
zstd bytes on a bounded filesystem worker without parsing or decompression.
Captures retain their attributed immutable session; missing
session roots, overload, failures, and shutdown omit the best-effort artifact.
The writer creates capture directories with owner-only access and capture files
with owner read/write access, tightening existing capture-directory modes before
each write.
Operation attribution is accepted only for the scalar cache-diagnostic class and
uses the separate managed operation filename grammar. It does not fabricate a
prompt association, change lifecycle authority, or permit raw operation capture.

Live provider retry updates may carry bounded provider detail, but the
non-authoritative `events.jsonl` projection replaces it with only retry
category, attempt, delay, and retrying status. Watcher and agent-message
projections continue to derive solely from the closed retry fields.

Configured Provider execution uses the same generic commit boundary. Transient `_reported`
observations commit before exact generation and prompt/retry correlation; the harness
then publishes canonical provider facts or a requester-directed retry outcome. Terminal
response alternatives retain the existing recovery, persistence, tool dispatch, and turn
closure pipeline. See
[SPEC-provider-execution-reports-and-canonical-facts](../../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).
Standalone backend terminals publish their canonical accounting independently;
only its committed facts update live ledgers. Restore folds those same facts only
when their required session identity matches the session being rebuilt. It scans
unloaded durable journals through bounded read-only snapshots rather than
retaining exclusive session leases. Sequence-continuing Initial/New bindings
restore that ledger without recreating the old runtime branch. Post-dispatch
cancellation publishes one Unknown awaiting observation; only a terminal from
the same live provider generation may correct it without counting another
request. Provider loss, shutdown, and unload close remaining owners as Final
Unknown before runtime authority disappears. Final shutdown first force-passes
already prepared accounting facts through its existing teardown interception
policy, preserving their exact usage and order; it performs only a bounded
semantic-admission retry and reports failure instead of discarding an
uncommitted fact.
Peer requests routed to harness-internal tools use separate runtime loaded-agent
correlation for execution, wait, ephemeral, and unload lifecycle; they never
acquire transcript tool-call ownership, so their terminal facts remain
ownerless and non-transcript.
For each prompt, the harness alone resolves the effective
post-policy/provider-filtered tool snapshot used for definitions,
authorization, capabilities, and diagnostics, as specified by
[SPEC-tau-harness-prompt-dispatch](SPEC-tau-harness-prompt-dispatch.md).

The harness persists generic per-agent extension metadata commits. A shell
extension instance uses its configured name to own one workdir namespace and
publishes context from committed metadata; exact behavior is
[SPEC-per-agent-extension-workdirs](../../../specs/SPEC-per-agent-extension-workdirs.md).

## External-message reports and canonical facts

Extensions publish six transient `message.*_reported` events through generic
`Emit` publication and interception. A downstream post-commit consumer stamps
the authenticated extension's stable configured name and publishes the
corresponding immutable, must-pass canonical `message.*` fact. Canonical commit
persists the fact in the target agent journal (or session fallback journal for
unknown targets) before broadcast. Consumers cannot reject, replace, or mutate
a committed canonical fact. The harness owns no transport registration,
admission, ordering, deduplication, native routing, reply state, or
send-completion protocol.

The post-commit prompt consumer validates universal fields and immediately
creates one payload-free live wake for valid non-suppressed incoming facts. `message.sent`
becomes assistant context without activation. The sole tree-global foreground
tool round defers only branch-applicable transcript placement and provider
dispatch; it does not defer wake creation. Root, ancestor-above-assistant, and
sibling facts materialize immediately. The fact itself always broadcasts
immediately. Source advice resolves against the original decoded-frame receipt,
preserved through report and canonical publication; pull-only advice has no
independent deadline. Replay reconstructs the same branch-applicable context and
uncovered finite wakes as immediately ready while keeping pull-only wakes passive.
Known-equal edits retain their canonical facts and broadcasts, but create no model
item, placement obligation, live wake, or reconstructed replay wake.
It never resends transport traffic or rebuilds extension-private authority. Invalid or unavailable targets remain
committed and visible to subscribers even when no prompt projection is possible.
The complete schema, persistence, and projection contract is
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).
Agent-message and shared tool-round placement is specified by
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

## Provider model declarations and canonical state

Only authenticated configured provider extensions may publish transient,
interceptable `provider.models_declared` replacement declarations. Providers
declare routes only after local credential hydration and replace the declaration
when a later credential observation changes; this state makes no
remote-authentication guarantee. The generic
publication envelope snapshots the configured connection and provider kind so
parking, disconnect, or replacement cannot substitute publisher identity.
Extension-supplied persistence requests are ignored categorically.
Post-commit processing stages startup declarations until activation or publishes
protected harness-authored `provider.models_updated` current state before applying
the existing route, collision, availability, and restored-work reconciliation.
At that boundary the harness validates declaration entries independently, emits
one protected structured diagnostic for each rejected entry, and carries valid
siblings into the canonical replacement snapshot unchanged. Invalid metadata is
neither repaired nor allowed to suppress unrelated valid routes.
Canonical model state cannot be dropped or rewritten; the existing availability
projections retain their existing interception behavior. Each canonical snapshot
also carries the stable configured provider publisher so replacement and empty
snapshots remain attributable even though their delivery source is the harness.
Subscribe-time current-state catch-up synthesizes canonical updates with that stable
publisher and harness source metadata only. It is not durable replay, never
regenerates declarations, and never reruns their side effects. A deferred declaration applies only when the captured connection/configured
instance remains exact because model state is process-global. The payload and event-name contract is documented in
[SPEC-tau-proto-provider-data](../../tau-proto/specs/SPEC-tau-proto-provider-data.md#provider-model-declarations-and-canonical-state).

Configured Provider peers publish explicitly transient
`provider.quota_*_reported` observations through ordinary generic publication.
Only the post-commit consumer revalidates the captured live generation,
provider/route ownership, bounds, and epoch/sequence transition before mutating
ephemeral current state and publishing protected harness-sourced
`harness.provider_quota_changed`. See
[SPEC-provider-quota-pacing](../../../specs/SPEC-provider-quota-pacing.md).

`tau-harness` owns the daemon-side control plane for Tau sessions. It connects
clients and extensions, sequences events, applies interception, persists durable
session/agent facts, and delivers committed events to subscribers.

The harness also owns bounded, redacted peer and local-agent discovery
snapshots. A deterministic session-keyed runtime claim identifies the only
candidate socket; an exact admission handshake confirms the daemon's immutable
session and effective policy.
The caller's accepted `inter_session` settings snapshot filters outbound peer
discovery and exact message lookup against each target claim's canonical
project root before connection. The caller binds that local decision to stable
claim contents and the socket pathname's device/inode identity, then rechecks
both after exact-session admission and before discovery projection or message
submission so a same-id restart cannot reuse an earlier allowed snapshot. The
current session bypasses that remote policy. The target checks the same
logical direction against the caller claim and authenticates the live probe
before returning metadata. Local-agent messaging remains separate.
For ordinary cross-session messages, the same startup snapshot supplies the
optional outgoing sender notice. Sender callback authentication binds it to the
body and other request fields. After authentication, the target snapshots its
optional incoming recipient notice before durable receive publication. The
directional facts retain these distinct advisory values for exact replay;
recipient-local text is never returned to the sender.
The same event loop owns lazy canonical main construction for local CLI,
entrypoint, and UI paths, as well as bounded peer admission under
[SPEC-session-main-agent](../../../specs/SPEC-session-main-agent.md).
Connected remote input requires eligible loaded mains and defaults to the
bound main. Each main can assign a
different recipient in its own session based on the authenticated sending
session and agent.
If an authorized send names a worker and the receiver has no assignment for the
sender, the harness commits one receive to canonical main with authenticated
`intended_recipient` header metadata. A stale or mismatching assignment fails
closed. Postcommit completion
names the actual recipient and does not wait for model execution. In-memory
continuations are generation-bound. Historical review receipts retain their
original meaning; new sends do not create review holds.
The committed directional facts, sequence-aware semantic placement, runtime-only
recipient wake, branch acknowledgement, canonical provider rendering, and
replay boundary are specified across harness and core by
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).
Historical peer-created endpoints carry a reserved, non-inheritable metadata
marker in the immutable ordered `AgentStarted` creation fact. Replay restores
that marker before extension-query teardown classification. Interception cannot
drop or rewrite the protected creation fact, and general metadata intake cannot
set, unset, or inherit this key. Peer content remains an untrusted request rather
than user authority. An authenticated attached-UI submission can adopt the
reusable endpoint: its durable prompt and live branch become user-originated
only after semantic commit, independent of payload claims.

## Watch ownership

The harness owns the live acyclic topology, endpoint retirement, sanitized provider-work snapshots, and notification fanout specified by [SPEC-agent-watch](../../../specs/SPEC-agent-watch.md) and [GATE-agent-watch-acyclic-topology](../../../specs/GATE-agent-watch-acyclic-topology.md). Display labels remain separate from topology.


## Skills

Keep user skill behavior in step with core-shell project skill behavior.
Document intentional differences in
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).
The harness shares one activity-driven scan of its host's user roots across
agent loads. Shell workdir changes do not invalidate that scan.

The harness atomically replaces each extension connection's complete discovery
source, validates bounded skill/AGENTS.md items, and resolves stable collision
slots. Session winners drive role preflight and agentless UI completion. Every
agent initialization starts from that baseline and freezes its own finalized
skill and discovery snapshot.

Role/group visibility filters run after role-neutral collision and loadability
selection, never exposing hidden duplicates. The harness filters each AGENTS file
independently and removes its header before discovery versioning. It checks
required skills per role at startup and against each final eligible set.
Malformed metadata fails open and reports file-specific retained Warning+Alert
notices from admitted snapshots or encountered live reads. Skill bodies stay
live while eligibility remains frozen; previews use the same initial snapshot
and envelope renderer without inferring or creating delivery receipts.

User `:skill <name> [args]` and `:skill:<name> [args]` expansion uses the selected
agent's frozen snapshot. New-agent initial commands defer expansion until
finalization. The model skill tool and lazy advertisements use the same frozen
state. Unknown, invalid, unreadable, or non-user-invocable commands emit a notice
and are not submitted.

Extensions that register with `extension.session_context_provider_register`,
subscribe to `session.started`, and publish session-wide prompt context such as
skills and AGENTS.md files must acknowledge completion with
`extension.session_context_ready`; eager startup waits for that acknowledgement
before considering startup discovery complete. Plain `session.started`
subscribers and per-agent-only context providers are not waited on unless they
explicitly register as session context providers. Role `required_skills`
validation runs after that startup/session skill discovery has completed. The
harness checks exact skill names against the selected model-visible skill
winners and verifies that the winning source is loadable with the same bounded
read/frontmatter rules as the `skill` tool. Roles with missing, hidden, or
unreadable required skills are removed from role selection/delegation and get a
mandatory replayable `harness.config_error` notice; if the selected/default
startup role is removed, startup fails rather than falling back silently.
If a conversational UI requests a configured canonical main before readiness,
the harness disables an unused implicit ordinary role with missing required
skills without aborting startup. Main creation validates the winning role
without selecting another candidate. Explicit `--role` and headless startup
retain their preflight failures.
Session registration, complete source snapshots, and readiness cross ordinary
interception and commit before they atomically update projections or release the
barrier. Finalization stores one durable replaceable discovery side-state fact;
it does not itself append transcript messages. Before already-authorized
inference, the harness appends a passive canonical user message with new or
changed items, comparing each identity against its latest surviving delivery.
Skill advertisements share one `skills` envelope; each instruction file has its
own `agents_md` envelope. Changes and reversions carry update markers; instruction
updates include the shorter usable representation. Unchanged instructions are
redelivered only if their current bodies cannot be recovered from the retained
context. Original context occurrences supply receipt authority; compaction
replacement content does not.
The harness delivers a workdir refresh in the existing continuation after the
complete tool-results block, never in a tool body or system/developer template.
See
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).

## Daemon and provider reliability boundaries

Harness startup accepts one complete normalized `HarnessSettings` snapshot before
any configured process launch. Extension resolution, provider and secret inputs,
roles, tool policy, retention, and prompt settings derive from that snapshot, and
runtime baseline lookups retain it instead of rereading configuration. Missing
optional user configuration remains a valid built-in snapshot; an existing
unreadable or invalid layer fails startup with context. This is not a live-reload
mechanism: an already-running harness keeps its accepted snapshot.

`ServeOptions` has opt-in hermetic-test controls that bypass ambient startup
override transports and require an exact resolved extension-name set before any
configured child is spawned. Defaults preserve normal daemon configuration.
These controls constrain deterministic test composition; they are not an
extension sandbox or production security policy.

Configured extension children are trusted local executables with limited protocol
authority, not hostile transport peers. The controlling boundary is linked from
[`SECURITY.md`](../../../SECURITY.md) and
[`SPEC-tau-harness-session-state`](SPEC-tau-harness-session-state.md#extension-data).
Reviews must not conflate that boundary with external adapter payloads or
cooperative cross-harness messaging.

Extension prompt-fragment declarations cross ordinary interception and commit
before the harness replaces the exact configured connection's runtime
source/name projection. Pre-Ready declarations reserve activation capacity and
block Ready while parked; prompt assembly consumes only committed active
fragments. See
[SPEC-prompt-fragment-declarations-and-projection](../../../specs/SPEC-prompt-fragment-declarations-and-projection.md).

The harness daemon listener is cooperative same-user local IPC. Each shared
runtime daemon first acquires one exclusive lifetime `flock` at a full-BLAKE3
session key. To reserve a socket prefix, it atomically creates an `.owner`
symlink to the claim. It starts with four hex digits and adds one on each
collision. The daemon can reclaim a stale socket only if the reservation
matches. It binds the socket before taking the separate durable store lock and
publishes the prefix length in the claim when ready. It holds the claim until
listener retirement, transport shutdown, and the end of all session storage
authority. PIDs and process generations never participate in
routing or liveness decisions.

Exact lookup opens only the requested claim. An absent or safely unlocked claim
linearizes as not running; a contended claim whose socket cannot complete exact
session admission is incomplete. Explicit diagnostic listing returns only
exact-admitted responders and separately reports omitted incomplete claims;
strict implicit target selection still requires a complete snapshot. Peer
discovery likewise retains verified compatible responders while marking a
snapshot incomplete when another candidate fails. Each candidate exchange has
its own bound inside the whole-call deadline so one incompatible responder
cannot consume the complete probe budget. Every routed socket client declares
the expected session and receives `session_accepted` before semantic traffic.
The built-in `tau-runtime-probe` remains semantically quarantined after exact
admission: it may request only `get_current_session` diagnostics or disconnect.
It cannot subscribe, inspect agents/debug/tree state, request shutdown, or
consume the completed-client `max_clients` retirement budget.
The wire contract is specified by
[SPEC-tau-proto-session-events](../../tau-proto/specs/SPEC-tau-proto-session-events.md).

Accept-loop shutdown must use an owned wake/cancellation primitive tied to the
accept thread, not polling sleeps and not the filesystem socket pathname. Runtime
socket paths can be removed or replaced while a cloned listener fd remains live, so
shutdown correctness must not depend on reconnecting to that path. Internal wake
traffic is control-plane state only and must never be forwarded as a harness
client.

The harness validates provider prompt ownership and derives public routing identity, but providers retain streaming and response-throughput authority under [SPEC-provider-response-streaming](../../../specs/SPEC-provider-response-streaming.md). Public stats are content-free and transient; they never become transcript, editor, prompt-stdin, or final-response content.

The harness owns a session-bound `AgentCreatorTopology` and separate
`AgentCostLedger`. Topology accepts only authenticated same-session
`AgentStarted.creator = AgentCreator::Agent` edges, preserves the first valid
edge, and retains relationships through individual runtime retirement.
`parent_agent`, remote provenance, and legacy missing creators contribute no
edge. Accepted response usage increments self cost and every creator ancestor's
inclusive subtree cost with saturation. Ordinary response cost estimates reset
on restart. On Resume and sequence-continuing Initial/New, the harness rebuilds
costs from authorized, committed standalone accounting facts and authenticated
creator edges for the same session, including those of unloaded durable
members. Complete transient stats snapshots update the changed agent and each
loaded creator ancestor.

## Agent navigation authority

The immutable session runtime owns loaded-agent navigation modes alongside membership
and routing. Modes affect UI eligibility only, never loading, routing, delivery,
watches, execution, or model behavior.

The event loop applies both authenticated explicit UI writes and the implicit
`active` write caused by admitting a visible human prompt to an existing loaded
target. Ordinary interaction publication must commit before runtime acceptance
ordering advances or the dependent mode/stats publication and prompt admission
can run. Interception leaves those dependencies pending; rejected publication
rejects the UI input. A newer explicit navigation write suppresses the delayed
implicit write. Complete harness stats are the only UI
projection authority; CLIs and transcript replay must not infer a mode change.
Connected peer input uses existing recipients and retains their navigation
defaults.

The wire contract is specified by
[SPEC-tau-proto-session-events](../../tau-proto/specs/SPEC-tau-proto-session-events.md).

## Directed agent roster

The event loop owns a bounded, read-only current-session roster RPC for local UI
connections. It reads current and ever-loaded caches atomically seeded from
validated committed membership before runtime restoration and updated only after
later membership commits. Restore/commit failures invalidate the projection.
The RPC checks the entry limit before cloning ids, joins live runtime/navigation
state, then adds shallow bounded creation facts.
Live rows also copy phase/title and detailed turn activity directly from each
agent's harness-owned runtime projection.
Results are correlated and requester-directed; they are not events and never
enter persistence, interception, publication, subscription replay, or extension
delivery. Exact wire behavior is specified by
[SPEC-tau-proto-session-events](../../tau-proto/specs/SPEC-tau-proto-session-events.md).
The harness owns configured-instance Secret storage, payload-opaque RPC routing,
and the default fail-closed outer Linux namespace launcher. If the operator
opts for external filesystem isolation, they supply the mount policy. In the
default mode, the launcher masks the whole secret root,
mounts an ephemeral read-only materialization of the merged config/state provider
snapshot only for configured Provider instances, and fails supervised startup
closed. Every configured Provider gets the same immutable credential-free
`Configure.settings_files` snapshot; a memory-only
preview gets that snapshot without the providers mount, while Tool
instances receive neither surface, as specified by
[SPEC-extension-secret-storage](../../../specs/SPEC-extension-secret-storage.md).
For built-in Providers, startup locks each mutable instance directory, captures
one bounded disjoint-union generation from XDG config and state, rejects every
cross-layer duplicate, and resolves valid named API-key bindings without
forwarding those declaration values in Configure, publishes typed records under
the second-level Secret lock, and retains the same generation for
`Configure.settings_files`. A typed component identity survives argv wrapping
and prevents external replacement commands from gaining this authority. Actual
absence suppresses stale credentials; source errors preserve the previous record
and follow required/optional extension startup policy. Memory-only startup
forwards the credential-free settings generation needed for model declarations
without resolving or materializing credentials.

Shared Hello admission follows
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md):
major skew rejects before configuration, while same-major minor skew continues
without a negotiation round trip. Generic socket peers add no harness notice;
harness-launched configured extensions emit one live, process-replayable,
non-journaled warning.
