# ARCH-tau-client: tau-client architecture

Run named and bearer socket operations on application workers. Both runtimes
divert private deliveries before dispatching to handlers. After local Ready,
socket workers wait for harness activation. If startup or history catch-up
stalls, workers can wait until disconnect. Setup deadlines start after
activation: twenty seconds for shared listener, attachment, and open calls;
ten seconds for named operations and publisher acceptance.

During final connection teardown, manual runtimes can call `shutdown_sockets()`
before joining workers. This permanently closes the socket lane and interrupts
even pre-activation waits while ordinary output remains available until `finish()`.

A discovery overflow fails and closes the subscription.
To recover, start a fresh watch for a new snapshot. The writer interleaves socket
chunks with ordinary commands using an independent bounded FIFO. Neither
dispatch nor the writer waits for receive credit. See
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md).

`MessageAcceptanceClient` uses the existing bounded detached writer and leaves
correlated replies in the manual receive loop. It checks Configure protocol
support before sending and never falls back to ordinary report emission. Only the
directed accepted result establishes canonical input ownership; a lost result leaves
its outcome unknown. Acceptance does not promise filesystem durability.
`start_request` allows new acceptance; `start_existing_request` uses the same
correlation and protocol guard but can only confirm retained input. This lets
bridges decline new traffic while accepting a valid, authorized duplicate.
`start_pending_request` uses the same writer and manual receive loop for
requester-directed scheduler reconciliation. It assumes protocol 25.1 and does not negotiate features. The caller retains
request scope and unresolved
submissions; a snapshot cannot settle acceptance or prove provider delivery.

`BridgeReceiverClient` shares the bounded detached writer and leaves correlated
results in the manual receive loop. Shared opt-in config and versioned snapshot
types do not own storage, retries or designation changes. Each bridge serializes
snapshot updates and fences stale automatic resolutions against manual handoffs.
See [SPEC-bridge-receiver-designation](../../../specs/SPEC-bridge-receiver-designation.md).

`BlobClient` uses existing bounded detached output and leaves correlation to
the ordinary receive loop. `BlobUpload` and `BlobDownload` keep
transfer state separate from transport and tool lifecycle; downloads verify exact
original size and digest before exposing bytes. They provide no direct operational
filesystem access. See
[SPEC-shared-blobs](../../../specs/SPEC-shared-blobs.md).
`BlobDownload::with_max_bytes` lets consumers set a larger explicit bound;
the ordinary constructor retains the 16 MiB limit for image/clipboard callers.
Consumers retain Close authority for rejected Open descriptors without allocating
original buffers.

For changes to this shared harness-extension interface, follow the approval
requirements in
[GATE-persistence-and-extension-interface-change-approval](../../../specs/GATE-persistence-and-extension-interface-change-approval.md).

`tau-client` is the shared runtime for Tau extension protocol peers. It sits
above `tau-proto`, which owns the wire messages. First-party extensions now use
`tau-client` directly; the former compatibility startup helper crate was removed
after the migration completed without a protocol break.

Typed and raw event handlers expose optional harness-owned live publisher
metadata. They do not infer identities for replay or synthesized frames that
omit it, nor authenticate names carried inside opaque custom payloads.

Opted-in executables can place `prepare_inspection` before runtime registration
and state construction. It advertises declaration inspection, consumes purpose
selection, and either emits a bounded typed terminal inventory or returns an
ordinary configured connection. The latter resumes any runner family with the
same Configure and unread buffered input, without another Hello. Existing runner
APIs alone do not advertise support, and cannot undo preconstructed-state effects.
This branch never creates operational client handles or calls normal handlers;
see [SPEC-extension-declaration-inspection](../../../specs/SPEC-extension-declaration-inspection.md).

Configure supplies the stable extension instance name used by instance-scoped
state such as per-agent workdir metadata. The client runtime exposes committed
metadata events and context publication to the extension; it does not choose a
shared filesystem namespace or seed workdir state across instances. See
[SPEC-per-agent-extension-workdirs](../../../specs/SPEC-per-agent-extension-workdirs.md).
Configuration contexts expose read-only resolved secrets and
`absent_optional_secrets` metadata without inferring optionality from missing
values; the harness owns the instance-scoped resolution snapshot.
Typed discovery helpers publish complete transient session or correlated
per-agent source snapshots. Context readiness requires the exact
`AgentInitializationId` received with `session.agent_loaded`; helpers do not
provide an uncorrelated compatibility path.

The runner writes `Hello`, requires the initial harness `Configure`, installs an
immutable logical-to-wire tool-name scope, constructs state, and dispatches
initial Configure handlers exactly once. It then writes static declarations,
accepted Configure-derived declarations, and `Ready`, in that order.
The Hello advertises `tau-proto`'s compiled protocol revision. The client does
not negotiate or independently enforce skew; harness admission is governed by
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md),
and the first admitted harness response remains Configure.
`startup_event` preserves durable `Emit` metadata, while
`startup_transient_event` sets `Emit.persist=false` for runtime-only declarations;
both retain their builder order before `Ready`.
[SPEC-peer-event-publication](../../../specs/SPEC-peer-event-publication.md)
governs publication metadata and persistence classification.
Tool helpers always publish transient `tool.registration_declared` /
`tool.unregistration_declared` inputs rather than harness-owned canonical state;
the complete downstream contract is
[SPEC-tool-declarations-and-canonical-state](../../../specs/SPEC-tool-declarations-and-canonical-state.md).
First-party Tool/Core/Provider producers submit transient `tool.progress_reported`
observations rather than harness-owned `tool.progress` facts. Submission only
acknowledges local writer admission/flush; interception and downstream
routed-call validation determine whether the harness later publishes canonical
progress. See
[SPEC-tool-progress-reports-and-canonical-facts](../../../specs/SPEC-tool-progress-reports-and-canonical-facts.md).
Terminal Tool/Core/Provider producers use the typed result, error, and cancellation
report helpers. `ToolTerminalOutcome` centralizes conversion from pure
canonical-shaped dispatch outcomes to `tool.*_reported` wire events so
production handles and test-channel adapters cannot drift. Contextual tool
helpers bind the routed call id, final wire name, and originator where present;
raw `ClientHandle` helpers deliberately perform no correlation or name scoping.
All report helpers set explicit `persist=false` metadata. Generic `emit` remains
wire-mechanical and does not rewrite canonical names. Local flush or queue
admission does not acknowledge report commit, routed-call validation, or
canonical completion. See
[SPEC-terminal-tool-reports-and-canonical-outcomes](../../../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md).
Provider producers are authorized only for their own routed ordinary calls;
these helpers grant no shell or generic tool-registration authority.
The `provider_attempt_admission` capability advertises content-free preparation
and single-use execution grants. Providers register the routed Prepare, Execute,
and Release handlers; `Prepared` reports credential resolution without reserving
a slot, while `Ready` reserves one. A client flush does not acknowledge harness
acceptance of a grant or failed-attempt report. The client does not own logical retry
timers, manual claims, or prompt rematerialization policy. See
[SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md).
`ClientHandle::request_notice` and `request_notice_detached` send the dedicated
`extension_notice_request` message. They expose only message and level; the
harness owns the resulting notice kind, source, visibility, transience, and
publication. Generic `emit` does not authorize an extension-authored
`harness.notice`. See
[SPEC-extension-notice-requests](../../../specs/SPEC-extension-notice-requests.md).
Configure-derived declarations are buffered while handlers run so they override
same-name static defaults without becoming visible before configuration is
accepted. Rejection emits `ConfigError`, discards buffered declarations, and
withholds `Ready`; any `ConfigError` emitted after `Hello` and before `Ready`,
including from a state factory, rejects the same startup transaction. Ordinary
manual startup returns that rejection as an error rather than returning a
runtime that never became ready. Later configuration may change extension-owned
settings but not the tool prefix. This implements
[SPEC-extension-tool-prefixes](../../../specs/SPEC-extension-tool-prefixes.md).

The manual-loop runtime uses the same startup writer and dispatch machinery, but
hands receive-loop ownership to the extension. It starts a reader thread, exposes
`recv`/`recv_timeout` for blocking or timer-driven receive loops, exposes
`try_recv`/`wait_for_wake` plus `ManualRuntimeWaker` for reactive loops that
combine harness input with extension-owned side channels, and exposes
`dispatch_one` for decoded messages. Wake notifications are coalesced and
payload-free: the reader thread wakes after queueing harness input/EOF/errors,
and extension workers must enqueue their own side-channel work before calling a
cloned waker. Reactive callers are responsible for draining all ready sources
fairly after each wake, because one wake may represent multiple ready items.
Extension state and handlers stay on the caller thread; only the protocol reader
and writer need to move to background threads.

The reader has one deliberately unstable, doc-hidden local-observation seam for
the built-in Provider's disabled-by-default TRACE diagnostics. A startup trace
interest check gates real-decode byte and elapsed-time capture; when disabled,
the reader takes its plain decode path with no observation-specific clock,
allocation, byte sizing, hashing, I/O, trace construction, or retained
observation state. The consuming one-shot, doc-hidden path selector is an
explicitly approved unstable internal seam: it reveals only this operator gate,
invokes exactly one consuming branch, and cannot be reused after selection.
When enabled,
the manual runtime exposes only fixed scalar frame bytes, decode duration, and a
monotonic receipt instant for immediate process-local consumption. The seam
does not expose payloads or protocol identifiers and creates no supported client
API, wire field, event, journal fact, or acknowledgement.
The consuming lifecycle is documented by
[ARCH-tau-ext-provider-builtin](../../tau-ext-provider-builtin/specs/ARCH-tau-ext-provider-builtin.md).

The builder preserves the first-seen order of startup subscription selectors
while coalescing exact structural duplicates. It does not collapse logical
overlaps such as `Prefix("tool.")` plus an exact `tool.started` selector.

Outbound frames go through a writer thread owned by `TauExtensionRunner`.
`ClientHandle` is cloneable, serializes writes through that thread, and normally
waits for each frame to be encoded and flushed before returning. During initial
Configure dispatch, capability declarations return after entering the startup
buffer; the runner later reports their encode/flush failure while draining that
buffer before `Ready`. A protocol encode or flush failure reaches the
acknowledged caller as `Encode` or `Io`, respectively, and stops the writer.
A closed or panicked writer is reported as `ClientError`. Detached enqueue
helpers are also available for background workers that must not block the
protocol reader on output backpressure. Detached output enters one shared FIFO without blocking on the
one-item writer notification/command transport. The FIFO retains at most 64
frames and 8 MiB of aggregate measured encoded bytes across startup and runtime;
exhaustion returns `Overloaded`. Every frame, including synchronous and
runner-owned startup output, also has an individual 8 MiB encoded limit.
Synchronous and runner-owned startup output may backpressure on the transport,
preserving flush acknowledgement and startup ordering. `PeerOutput` can carry an
owned typed message plus one exact counting measurement across an in-process
producer's scheduling checks into the same client admission. Admission therefore
does not need to traverse that value again and does not retain a second full
payload; the writer remains the sole transport serializer and owns later
encode/flush errors for accepted detached frames.
The client exports this same counting measurement and individual-frame limit so
effectful producers can budget an actual complete envelope before submitting it;
payload byte counts are not a substitute for frame admission.

`ChannelRouteClient::try_accept_pinned` admits a typed frame for a negotiated pin
to the detached FIFO without blocking. It returns a per-frame completion ticket
on admission and a definite rejection if it does not enqueue the frame. Each
writer allows up to 64 outstanding tickets, counting queued and in-flight frames
and unread results. Dropping a ticket leaves its frame in FIFO order. Wait for
completion on a worker outside the publication fence and off the reader path.
A successful completion confirms the local write and flush. A lost completion
or transport error leaves peer receipt unknown. Only the separate canonical
result can establish remote acceptance.

Effectful stream producers can reserve one of 64 payload-free detached-capacity
tokens before starting work. Runtime admission and callback arming are atomic
under the queue lock. When capacity is released or the writer closes, the client
takes armed callbacks under that lock and invokes them outside it. Payload-free
wakes are coalesced retry hints, not reservations. The queue shares waker
references without cloning or destroying caller wakers under the queue lock.
When the FIFO lacks capacity for a frame, `send_detached_or_arm` returns
`Overloaded` and arms a wake. An oversized frame fails permanently with
`FrameTooLarge` without arming a wake.
Dropping a token releases its registration. Callbacks must not block or retain
output payloads.
The checked `send_after_detached` call provides an acknowledged runtime ordering
barrier behind earlier accepted detached frames, so producers can send final
output after accepted reports. Ordinary `send` does not provide that barrier.
Stream producers continue draining pipes while detached capacity is exhausted,
then use the ordered barrier only after process draining has ended. See
[SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).

Before `Ready`, the FIFO retains accepted output without writing it. The writer
activates draining after flushing `Ready` and before acknowledging it. The writer
then drains a captured batch before processing the next command, so runtime
output cannot overtake pre-Ready output. If shutdown already closed admission,
the writer reports `WriterClosed` to the runner and still drains accepted output.
A successfully admitted pre-Ready `ConfigError`
instead rejects `Ready`, activates draining, and remains behind every earlier
accepted detached frame; synchronous pre-Ready `ConfigError` likewise drains
earlier accepted FIFO entries before its acknowledged write. `Ready` is
runner-owned, linearized with pre-Ready `ConfigError`, and rejected by raw
synchronous or detached handle APIs rather than being admitted as ordinary
output. Synchronous startup decisions serialize through command enqueue, but
detached ConfigError admission does not wait for command capacity or a flush.
If detached rejection wins while Ready is waiting for command capacity, the
writer skips the uncommitted Ready command. Active writer turns drain only a
captured batch before checking the command transport again, so continuous
detached refill cannot starve synchronous output. Shutdown closes admission,
activates any pre-Ready FIFO, and drains every accepted entry before terminating
the writer.

`ProtocolIoMeter` is a protocol-mechanical frame counter shared by UI and
extension transports. It groups already-decoded/encoded frames by delivered or
emitted event name, or by `message.*` for non-event protocol frames, and records
encoded byte counts. The default meter used by extension transports remains
cumulative-only; the interactive UI explicitly opts into detailed diagnostics.
Those diagnostics classify two orthogonal axes: the initial connection remains in
`cold-attach` through the non-replay `session.replay_complete` boundary, while
each delivery independently retains its replay/non-replay marker. Later
per-agent replay therefore appears as `steady.replay`, not cold attach. For
selected high-volume events the diagnostics retain only already-observed frame
size distributions and content-free classifications: tool-result display/provider
content presence and missing-display occurrences; exact agent-stats duplicates
within the observed loaded epoch; and
exact/sequence-only/substantive quota changes. Agent comparison state resets on
load, unload, and session start; quota comparison state resets on session start.
Equality caches are also separated by attach and replay dimensions, so a replay
snapshot is not counted as a duplicate predecessor for the first live snapshot.
The codec returns the byte count from the real read or write, and the meter never
re-encodes a payload solely for accounting. These diagnostics do not log payload
content, suppress events, or change event semantics.

The meter does not subscribe to events, affect replay/live filtering, own
lifecycle policy, or call back into the harness. The harness may depend on this
protocol-I/O utility surface without depending on tau-client runner or extension
lifecycle abstractions. Per-direction keys are capped and overflow into an
`other` bucket so extension-owned custom event names cannot grow the harness's
debug accounting state without bound. Detailed measurement keys are a fixed set
derived from built-in event types, and percentile histograms use fixed
logarithmic buckets rather than retaining individual samples.

Extensions that intentionally leave background workers running after disconnect
can opt into a detached-writer run mode. That mode preserves startup and handler
error reporting but does not join the writer at shutdown, so harness
`Disconnect` latency does not depend on queued background output.

Extensions whose background workers need a persistent outbound handle can use
the detached-writer state-factory entry point. The factory runs after scope
installation and before Configure dispatch; synchronous public output remains
startup-gated and detached output is held until `Ready`. Only the initial
Configure dispatch thread may use ordinary synchronous output during callbacks,
including through handles cloned by the factory.

Manual-loop extensions use the same startup staging. Their state factory runs
before Configure dispatch, with the same output gates, and timer branches can
use `ManualExtensionRuntime`'s separate `handle()` method.

Config-gated extensions that cannot know their startup declarations until after
an initial `Configure` can use the deferred manual-startup entry point. That
mode writes and flushes only `Hello`, starts the reader/writer threads, and
returns before any `Subscribe`, `Intercept`, startup `Emit`, or `Ready` frames.
The caller then receives configuration, sends explicit dynamic startup frames
through `ManualExtensionRuntime` helpers (including `startup_local_tool` for
scope-aware logical registrations). Dynamic subscription can either select one
live-only set or provide explicit historical and live sets; the latter preserves
ordinary replay-before-live catch-up semantics for a late or respawned manual
extension. The caller completes startup exactly once with `startup_ready`.
A fatal initial dispatch or declaration flush error closes startup permanently,
even if the caller dispatches another Configure.
Static builder declarations are rejected in this mode so a
config-gated extension cannot accidentally leak pre-configuration subscriptions,
intercepts, tool registrations, action schemas, or ready text. After `Ready`,
the runtime has the same blocking receive, reactive wake, dispatch, finish, and
detached-finish contracts as other manual-loop users.

Event handlers are either typed payload handlers or raw delivery handlers. Typed
handlers cover the built-in `EventPayload` variants, including common runtime
events needed by extensions that fold session, agent metadata, cancellation, and
side-agent result state; raw handlers are available for unsupported first-party
or custom extension events. `on`/`on_raw` and `on_live`/`on_raw_live` populate
`live_selectors` and skip replay-marked deliveries. `on_restore` and
`on_raw_restore` populate `historical_selectors` and run only for replay-marked
deliveries, which include both durable restore facts and catch-up snapshots such
as `session.agent_loaded` or `harness.session_dir`. Tool and action helpers are
live-only side-effect handlers. Tool helpers also skip `tool_start_observer`
deliveries before matching wire names. Typed and raw event callbacks still
receive these starts for observation.

Raw handlers normally add their selector to the startup subscription set. For
deliveries that the harness routes through another protocol contract, such as
provider-kind prompt deliveries, routed raw handlers reuse the same dispatch and
replay filtering without adding a startup subscription. This keeps provider
direct-routing support from broadening replay or broadcast event access.

Configuration handlers deserialize the CBOR configuration into the requested
type. Decode failures and handler application errors emit `ConfigError` frames
and the runner continues processing later messages. Handlers can register a
configuration-error hook for fail-closed cleanup; that hook runs before
`ConfigError` is emitted for both typed decode failures and application
failures.

Extensions whose lifecycle policy must run before typed decoding can register a
raw configuration handler. Raw handlers receive the original `Configure` message
and can parse it explicitly after checking runtime state; returned errors still
emit one `ConfigError` and do not stop the message loop.

Action helpers mirror the startup/dispatch split used by tools. `publish_actions`
adds `PeerCapability::ActionProvider`, emits an `action.schema_declared` startup
event before `Ready`, and action
handlers subscribe to `action.invoke` while dispatching only live deliveries whose
action id matches the declaration. Extension/instance-level action routing
remains a harness responsibility because configured instance names can differ from
protocol `Hello` names; tau-client does not broaden subscriptions or process
replay-marked action invocations.

Context-provider helpers are startup publication helpers only. They emit the
existing `extension.context_provider_register`,
`extension.session_context_provider_register`, and
`extension.prompt_fragment_publish` DTOs before `Ready` without owning the
runtime lifecycle: extensions still subscribe to session/agent events, fold any
state they need, publish context values, and choose when to emit
`extension.context_ready` or `extension.session_context_ready`. `ClientHandle`
provides small readiness emit helpers for those two DTOs, but readiness policy
and correlation remain extension-owned.
The session-provider registration helper and session-readiness helper emit transient
wire publications. Session skill and AGENTS.md producers must do the same; the harness
commits them before downstream effects under
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).
The per-agent registration and readiness helpers also emit with `persist=false`.
Per-agent value producers use `persist=false`; the harness
commits all three events before projection or wait release under
[SPEC-per-agent-context-declarations-and-readiness](../../../specs/SPEC-per-agent-context-declarations-and-readiness.md).
Prompt-fragment startup events are transient declarations: the harness commits
them through ordinary interception before activating their prompt projection.
See
[SPEC-prompt-fragment-declarations-and-projection](../../../specs/SPEC-prompt-fragment-declarations-and-projection.md).

Manual-loop extensions that need harness-owned extension-data storage can use the
extension-data RPC helper. It generates a request id, sends the existing
`ExtensionDataRequest` frame, waits for the matching `ExtensionDataResult`, and
buffers unrelated harness frames back into the manual runtime so later
`recv`/`dispatch_one` calls still see them in order. The helper does not add
storage policy, path validation, or background demux ownership to tau-client; the
harness still owns storage boundaries and the extension still owns how storage
errors map to feature behavior. Generic helper requests omit
`expected_session_id`; for Session scope, the harness therefore binds them to the
frame-admission session. Session-aware request helpers instead put one exact
`expected_session_id` on the existing frame; the harness remains the sole
validator and rejects admission when it names a different session than the
daemon's immutable session.

Manual-loop receive results distinguish timeout, clean input EOF, and protocol
`Disconnect`. Non-blocking `try_recv` has separate message, input-closed, and
empty states because timeouts are only possible for `recv_timeout`. Clean input
EOF allows the caller to keep running local timers or side-channel completions
and emit post-EOF output before graceful writer shutdown. `finish()` always shuts
down and joins the writer; it joins the reader only after EOF or another already
finished reader state, because arbitrary blocking `Read` implementations cannot
be cancelled portably. If a caller stops before EOF, the blocked reader is
detached and exits after its next read completes. Protocol `Disconnect` is a
dispatch outcome; callers that may have blocked or long-lived background output,
or a still-open input stream during disconnect, can choose detached finish, which
returns state without shutting down or joining protocol threads.

Intercept handlers always produce exactly one `InterceptReply` for each request.
If the handler fails, the runner sends a pass-through reply first, then returns
the handler error so the extension run stops without leaving the harness waiting.

The optional Hello build identity comes from the reporting package, not the SDK.
The builder and declaration-aware bootstrap use the same identity without adding
a startup phase. Shared fixed-width package stamp slots take precedence over
caller-generated Git metadata; absent metadata remains unknown. The identity
provides diagnostics, not a protocol compatibility or trust assertion.
The opt-in build-script helper verifies an explicit checkout root rather than
discovering ancestors, rejects Cargo archive/vendor provenance, and registers
Git-state and tracked-file watches. Runtime consumers read only the embedded
metadata; they do not inspect repositories or inherited environment variables.
The legacy caller-module macro accepts independently validated metadata but
cannot establish that provenance by itself.
If Cargo cannot reliably watch a tracked input, the helper reports unknown while
keeping valid Git and file watches active. Source-directory symlinks permit limited
recursive watches; file symlinks and gitlinks cannot establish a fresh identity.

## Testing strategy

Tests in `src/tests.rs` are protocol contract tests for the reusable runtime.
They should cover startup frame ordering, subscription selector semantics,
writer-thread behavior, configuration errors, replay/live dispatch boundaries,
raw event dispatch, tool/action matching, intercept reply guarantees, context
provider startup publication, disconnect behavior, manual-loop
receive/dispatch/shutdown contracts, deferred manual startup, extension-data RPC
demux, builder validation, empty subscriptions, and plugin composition. Add
focused coverage when changing lifecycle, writer shutdown, replay filtering,
configuration, intercept, action dispatch, manual receive loops, extension-data
request correlation, or startup declaration behavior so migrated extensions do
not need to rediscover runtime regressions independently. Focused
`protocol_io/tests.rs` and `protocol_io/diagnostics/tests.rs` coverage owns
cumulative-counter compatibility, cold-attach boundaries, replay/non-replay
classification, selected payload attribution, bounded histograms, and
equality-cache reset boundaries.
`ExtensionDataClient` supports both blocking correlated operations and
caller-owned asynchronous admission. `start_request` sends one request and
returns its correlation id; a manual runtime keeps receiving ordinary harness
input and owns matching or invalidating the eventual result. Both forms
implement
[SPEC-extension-secret-storage](../../../specs/SPEC-extension-secret-storage.md)
without routing secret payloads through events or generic diagnostics.
