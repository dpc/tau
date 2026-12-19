# SPEC-tau-harness-session-state: Session State

## Record justification

Session state spans durable session and agent stores, harness cold restoration,
runtime routing and navigation classification, UI roster projection, and
extension-owned state, so no component-local owner can describe their shared
lifecycle and recovery invariants coherently.

## Non-destructive saved-agent unload

Shared original-byte blobs are not session-owned state: their digest
namespace and separate retention survive session deletion and saved-agent unload.
Persistent ephemeral sessions may explicitly use them, while memory-only
harnesses cannot inspect, create, or clean them. See
[SPEC-shared-blobs](../../../specs/SPEC-shared-blobs.md).

Operator unload supports durable members only and preserves both the agent
transcript and complete session membership history. A known durable historical
member that is already absent is an idempotent success. Unload rejects accepted
target-owned prompt, provider, tool, wait, compaction, startup, accounting, or
publication work; membership-scoped ambient state such as timers and navigation
is retired only after the unload commits.
The centralized operator-unload classifier is the auditable owner of this
no-discard rule. Every future target-owned state that ordinary teardown would
cancel, fail, suppress, clear, or discard must extend that classifier and its
focused rejection coverage.

After an operator unload commits, the harness lets prior exact-generation
history reads finish and drains accepted writes and scoped I/O before releasing
the worker's journal and lock. The unload reply confirms that the worker has
left membership; lock release can follow. Workers retain their routes and storage
until an explicit unload or eligible idle retirement.

`agent_idle_unload` defaults to `4h`; `null` disables automatic retirement.
Only detached, durable delegates in `active_auto` that completed normally
qualify. The harness excludes main, human adoption, service endpoints,
active dependencies, outgoing watches, known timers, unread VM results, and
pending compaction, review, activation, or recovery work. Unscoped extension
activity holds defer all retirement.

The harness requires Done when terminal status was available. On restore, it
uses pinned history to prove completion and starts a fresh grace period without
reconstructing lost status. Before retirement, it rechecks whether the delegate
qualifies for explicit load.

The harness measures quiescence with a monotonic clock. Accepted work, timer
removal, and navigation reset the grace period; selection, attachment, and
polling do not. A parked UI can keep its transcript and draft, but new
attachments omit unloaded histories. Messages never implicitly reload a retired
worker. Disable automatic retirement if extensions depend on opaque per-agent
state or undeclared timers.

A later canonical fact addressed to that retired journal retains its source,
timestamp, and per-target order. The harness makes one attempt to acquire the
existing lock off-loop and verifies the original creation occurrence before
writing. The harness opens storage without loading membership or waking the
agent. If the append fails, the harness does not redirect it. Explicit reload
and final shutdown serialize with this writer handoff.

Explicit load requires durable membership history in the current session.
After restart, membership proves the immutable ID only. Recheck load policy,
lock and matching sequence-zero creation before restoring a single detached
parented worker. Require its original role, normal completion and no adoption,
uncovered activation or recovery debt. Install its route at membership commit
and report success after replay and discovery. No paid work, VM or watches
are restored by the command. Extension replay can still fire overdue timers.

Durable session state uses explicit lifecycle preparation. `Resume` requires a
valid manifest, existing lock, and both strict existing journals. `New` creates
missing state; valid same-id history is sequence-continued without rehydrating
the old runtime branch or truncating canonical bytes. Switch relinquishes agent,
ordinary, and restore leases as one group. Activity is lossy coalesced debt that
preserves prepared `created_at` and waits for its triggering frame disposition.

Exact-ID foreground provisioning uses a narrower exclusive creation mode. It
atomically creates the session directory and fails when any entry already
occupies that path, including valid state, a locked session, malformed or
partial canonical artifacts, and noncanonical diagnostic scaffolding. Failure
does not inspect, delete, repair, or claim the existing directory. Once created,
the session uses the ordinary new-session runtime and durable stores.

Explicit create-or-existing foreground provisioning performs the same atomic
directory claim. A successful claim starts the ordinary new-session runtime; an
already occupied real directory enters strict resume and must contain a valid
manifest, lock, and both journals. Malformed, partial (including a torn journal
tail), symlinked, or locked state normally fails without deletion, repair,
truncation, replacement, or overwrite. The lock, manifest, ordinary journal, and restore
journal must each be an exact regular file; admission never follows a
final-component symlink for any of them.

The explicit fixed-session `serve --create-or-existing
--reset-incompatible-session` opt-in permits a narrower destructive exception:
recognized unmarked legacy state or an older recorded wire major triggers a reset
of the selected session. Startup refuses newer, unknown, or malformed provenance;
equal-major corruption does not authorize reset. The marker records original writer
provenance independently of event bodies and disposable checkpoints, and replay
or append never advances it. Without opt-in, unmarked legacy journals remain
eligible at the protocol-marker check, subject to the separate project check
for agent loads. The harness rejects marked incompatible journals before decoding.

Startup probes under runtime and durable ownership before recovering either
session journal. When session provenance permits replay, startup preflights only
its loaded durable agents before partial rehydration and retains their locks
through agent preparation. Reset detaches only the selected session through the
ordinary rename-and-directory-sync cleanup boundary, then initializes fresh
session and agent identities. Shared agent journals and independent state are
not reset. Import of an incompatible marked agent refuses rather than resetting
an already-running session.

Reset diagnostics go to stderr, never readiness stdout. Successful fresh
startup uses ordinary readiness and bootstrap admission; bootstrap deduplication
applies to the new generation. Wire-major reset may discard readable journals
and cannot detect persistence-only incompatibility without a wire-major change.
It introduces no migration or independent persistence version.

## Session and agent stores

The session store owns first-transition durable membership facts such as
`session.agent_loaded` and `session.agent_unloaded`. Restored initialization
restates already-folded loaded membership transiently with a fresh initialization
ID rather than appending a duplicate membership fact. `session.started` and
`session.shutdown` are must-pass, immutable runtime/current-session snapshot
facts, but they are not folded into the durable session membership store. Agent
stores own durable transcript facts, including `agent.started`, prompt facts,
provider/tool results, harness-owned inter-agent message projections, and
per-agent metadata set/unset facts. Metadata is committed through the same
interceptable publish path as other ordinary events; the folded latest metadata
snapshot is replayed to subscribers before `session.agent_loaded`, and
inheritable entries are copied to child agents when an explicit or derived
parent is known. Explicit initial child metadata overrides a colliding inherited
entry as a whole, including its value and inheritable flag; noncolliding parent
entries still inherit. Tests should assert durable stores, not only runtime
delivery, when changing durable facts.

The atomically replaced `sessions/<id>/meta.json` manifest is canonical for a
durable session's existence and creation time, including an empty session.
Tau keeps this small commit marker in JSON so you can inspect it with tools
like `jq`. The marker changes infrequently.
`last_touched` is a derived ordering and retention hint. Cold resume acquires the
selected session's existing lock without creating a directory or lock file, then
revalidates this manifest while the lock remains held. A missing or malformed
manifest does not establish resumable existence and cleanup preserves the
unvalidated directory. A target deleted after CLI selection therefore fails
startup instead of being recreated as an empty session. New-session startup
retains the separate creating lock path.

Session startup, resume, durable session-journal appends, and accepted
prompt, message-wake, or replay activation of a loaded durable agent refresh
`last_touched`. The activation refresh projects operational use once per accepted
dispatch rather than once per transcript event or through a periodic heartbeat.
A refresh failure preserves the previous valid manifest and does not retract an
already-committed journal fact.

Agent stores also fold the latest `agent.initialization_context_set` as
replaceable side state. It carries frozen effective skills and the optional
rendered AGENTS.md bootstrap block but creates no transcript node and does not
advance the branch head. Cold resume refreshes every loaded agent before prompt
dispatch. Each resumed ordinary inference rebuilds its provider-visible system
prompt and tool definitions from the current process configuration and live
extension declarations; historical transcript and opaque provider context remain
unchanged. Prompt materialization never substitutes stale authority to preserve
reuse. Cold restart independently discards process-local continuation state, while
provider cache reuse or misses remain content- and provider-dependent. Every
finalization records its fresh process-unique initialization ID as a durable
replacement even when effective content is unchanged. Branching and compaction
still materialize the latest active bootstrap exactly once rather than compacting
stale ordinary history. See
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).

For each journal occurrence, the receiving harness requires a writer project
that matches its canonical startup root or an explicit
`agent_load.allow_project_roots` grant. It denies journals with unstamped or
otherwise unverifiable occurrences, regardless of grants. Current membership,
matching session IDs, and trace-export grants confer no load permission. If
the check denies a current durable member, the harness stops resume before
subscriber catch-up. Load denial never triggers reset.

After admitting a durable agent created in another session, the harness queues
a one-shot hidden notice for its next user prompt if the receiving session has
never contained that agent.
The notice warns that session-scoped tool and extension state can differ and
calls out timers as setup that may need recreation. Cold session resume uses the
same guidance in its restore notice because runtime can stop before the
agent-specific notice is folded into a durable prompt. The harness caches
ever-loaded membership for the bound session, including memory-only ephemeral
membership, so repeated prompt routing does not rescan journals and same-session
unload/reload does not produce a false warning. After cold resume, a historically
loaded id without a current live or pending route is classified as stopped for
local and external exact-message errors rather than as an unknown id.

Ephemeral session mode (`tau --ephemeral`) replaces the session membership store
with an in-memory store for the current harness process and suppresses
session-owned disk artifacts: membership logs, metadata/locks, debug
`events.jsonl`, per-session stderr logs, and session-scoped extension data.
This does not make agents ephemeral: the global agent store remains durable, so
prompts, responses, tool results, metadata, and sub-agent transcripts keep their
normal persistence. User/cache extension data, provider state, credentials,
configuration files, and runtime sockets are also outside the session-ephemeral
boundary.

Memory-only harness mode is a separate immutable policy. It always starts a
fresh session and uses process-local session and agent stores; it never resumes,
recovers, repairs, migrates, locks, indexes, or cleans durable state. Session
and agent events retain their ordinary in-process folding, ordering, and replay
behavior, while journals, metadata, checkpoints, debug JSONL, provider
captures, logs, extension storage, and retention mutations remain disabled.
The owned runtime socket and metadata pair are the only harness-managed files
permitted during the process lifetime and are removed after every handled exit
once the child is reaped.

Agents can separately be staged as ephemeral from the TUI (`:new` then
`:ephemeral on`). That policy is per agent: the harness marks the agent id before
the first semantic write, stores its transcript and metadata in the live
`AgentStore` only, and folds its `session.agent_loaded` membership fact in memory
without appending it to a durable session journal. Late subscribers attached to
the same daemon replay those memory records, but cold resume sees only durable
agents. Children of ephemeral parents inherit the memory-only policy so delegated
work does not accidentally create durable child transcripts.

## Semantic store durability

Memory-only agent and session stores fold the same semantic facts as durable
stores for live and same-daemon replay while creating no reserved state
directories, sidecars, locks, or event files. Journal `events.cbor` replay
validates framing, monotonic durable sequence numbers, path-safe store IDs, and
the same semantic event/parent invariants as live append. Read-only inspection
remains strict. Recovery under the writer lock truncates only an incomplete
frame header or payload at EOF. A complete frame that fails framing limits,
typed decoding, source-shape, sequence, or semantic validation fails closed
without changing that frame or any following bytes.

Journal-backed agent, ordinary-session, and session-restore facts use bounded
nonblocking admission before canonical acceptance. The live path advances
process-local sequence and folded state without filesystem I/O. One ordered
worker captures the exact journal EOF, writes a length-prefixed CBOR frame, and
then replaces any journal-derived checkpoint. Prefix, payload, or payload-write
failure rolls the journal back to that EOF. Failure to restore the old EOF
poisons later worker-side appends to that journal. Storage failures are
diagnosed and retried asynchronously without retracting accepted facts.
Recovery truncation is marked dirty for background sync.

Manifest replacement is failure-atomic but does not add a synchronous
stable-storage barrier. No durability barrier precedes provider, tool, renderer, or other external
effects. A crash may therefore preserve an external effect while losing its
journal fact. Process crash relies on ordinary kernel writeback; kernel or power
loss may lose or tear an unsynced suffix. This boundary is governed by
[SPEC-semantic-journal-writeback-durability](../../../specs/SPEC-semantic-journal-writeback-durability.md).

Durable sequence numbers count only records written to that stream. In a
durable session, memory-only ephemeral-agent membership is retained in a
separately sequenced process-local overlay. Late same-daemon replay validates
and folds the durable journal before composing the validated overlay; cached
membership never bypasses journal validation. Restart discards the overlay and
the corresponding ephemeral transcripts.

Only one real background completion is accepted for a globally unique tool-call
ID. Once a background result or error is recorded, later completions for that ID
are rejected during live append and replay. Duplicate detection is global, while
the known-call check remains branch-relative to the event's explicit fold parent
rather than the mutable tree head.

Unrouteable canonical external-message facts share the session stream with
membership records as specified by
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

The debug JSONL mirror is part of this boundary: content-bearing agent, prompt,
provider, tool, shell, or delegation events for ephemeral agents must be
classified before logging. New event kinds that carry agent transcript content or
reference prompt/tool-call ids must update that classifier and its regression
tests. Full `agent.prompt_created` observations are represented by a fixed-shape,
content-free summary of bounded identifiers and saturating counts; system text,
context items, tool schemas, and image bytes are never serialized into
`events.jsonl`.

Each debug JSON object and its trailing newline are serialized before immediate
nonblocking admission to one bounded process-wide FIFO. The detached writer
takes `<session>/events.jsonl.lock` separately for each line, seeks exact EOF,
appends and flushes, rolls a failed append back to the prior EOF, then releases
the lock. It never fsyncs. Lock/open/write work, worker shutdown, and queue
capacity never block harness event or lifecycle work. Overflow and recoverable
I/O failures may omit individual lines; uncertain rollback poisons the
process-wide writer. This non-authoritative diagnostic mirror does not promise
crash or power-loss durability: termination can lose queued lines or leave a
missing or torn final line, and restart neither repairs nor salvages that line.
At Tau startup, one detached best-effort retention pass uses a single wall-clock
snapshot and an inclusive cutoff. It first finalizes committed detached trees,
then removes expired sessions, derives every durable agent ever loaded by each
surviving canonical session, removes only expired unreferenced agent
transcripts, and finally removes expired `events.jsonl` regular files and
recognized compressed `.json.zst` provider captures below
`debug/provider-requests`. Session and agent deletion are nullable and disabled
by default; diagnostic deletion defaults to thirty days. A canonical session
with an uncertain manifest or journal aborts agent deletion for that pass,
while missing or malformed manifests remain noncanonical. Reference authority
streams each journal once and retains only durable loaded-agent IDs.
Candidate-specific refreshes consume only newly appended validated suffixes.
Any failure while finalizing or deleting whole sessions also aborts agent
deletion for that pass, because a detached session without a durable rename
boundary may return after a crash. Unload does not remove historical protection
needed for cold accounting restore.

Agent deletion requires an existing regular journal and exclusive ownership of
the existing lock. The candidate directory, all descendant files and directories,
and every recognizable journal record timestamp must be at least the configured
age. Unknown record formats, torn tails and missing or corrupt checkpoints do
not by themselves preserve an unused history. Inspection does not repair any
files or advance their mtimes. Under the lock, cleanup refreshes references and
rechecks identity and age. Before atomic detach it durably publishes a permanent
content-free retired-ID tombstone. Successful rename commits logical deletion;
recursive removal begins only after the staging name and canonical-source
removal are durably synchronized in that order. Staging removal is itself
directory-synchronized, and later startups re-establish the same committed
boundary before finishing recursive removal, regardless of the current policy.
A recent or future timestamp, lock contention, a replaced candidate, an unsafe
file type, or an incomplete filesystem or reference check prevents retirement
on that pass. Per-file diagnostic cleanup skips the current and
locked sessions, does not follow symlinks, and never removes canonical CBOR
journals, whole session directories, unrelated JSONL, stderr logs, or other
debug files.

`tau_harness::debug_log_timing` separately traces producer
serialization/admission and worker I/O. Worker records include exact monotonic
microseconds for EOF lookup, write/flush, and rollback, plus line byte count,
start/end EOF, and result class. Cycles over 500 milliseconds emit the same
content-free fields at warning level. These diagnostics remain tracing output
only: they never write recursively to `events.jsonl` or alter queue, append,
flush, rollback, or failure behavior.

The harness keeps incoming private action results out of debug JSONL. Diagnostic
event projections omit canonical action output and `:gccp connect` invocation
payloads.

The debug JSONL mirror also has a narrow temporary redaction exception for
`action.invoke` events with action id `email.auth.google.finish`: the harness
redacts raw action arguments because the current action schema cannot mark the
pasted Gmail loopback URL as sensitive and that URL contains a one-time OAuth
authorization code. Routed `ActionInvoke` delivery still carries the raw
argument to the owning extension. Future schema/protocol sensitive-argument
metadata should replace this action-id-specific debug-log redaction.

## Extension data

Extension-data RPCs confine paths to per-extension state roots, reject traversal
and symlink escapes, write private files/directories where supported, and enforce
per-file/per-directory-list quotas. Quota failures are reported as
`quota_exceeded`. These limits bound individual harness operations, not aggregate
extension disk usage across many files, arbitrary extension code, or protocol
deserialization before operation validation. Extensions remain trusted to execute
on the host.

In ephemeral session mode, `ExtensionDataScope::Session` is rejected before any
session data root is created. `User` and `Cache` scopes remain durable because
they are extension-owned non-session storage.

Every `ExtensionDataScope::Session` operation is bound to an expected session
identity before root selection or filesystem work. An explicit
`ExtensionDataRequest.expected_session_id` takes precedence; otherwise the
harness uses the session captured at frame admission, including across activation
staging. A target other than the execution-time current session returns
`SessionMismatch`. User, Cache, and Secret ignore the field. This check has no
generation guard, so reuse of the same session ID is outside its contract.

Session and User `AppendFile` hold the selected per-instance root's exclusive
advisory lock from path validation through quota check, append writes, file sync,
and new-file parent sync. This serializes cooperating append requests from harness
processes sharing one Tau state root and configured extension instance. Only
append participates: other extension-data mutations and arbitrary direct
filesystem writers are not linearized by this lock.

Append remains non-transactional and non-idempotent. An I/O or sync failure may
leave a partial or complete append. If a caller loses the result and retries, the
bytes may be duplicated; there is no receipt, WAL, or deduplication mechanism.

In memory-only harness mode, matching Session requests and all User and Cache
extension-data requests return Permission before resolving or creating any root.
A stale Session target still returns `SessionMismatch` at the earlier identity
guard.

Per-agent metadata is durable, extension-visible, and interceptable coordination
state rather than a secret store; key ownership is conventional and writers
remain subject to harness validation. Peers publish metadata mutation requests
with `persist=false`;
only the validated harness-authored canonical facts enter this durable
state. See
[SPEC-agent-metadata-requests-and-canonical-facts](../../../specs/SPEC-agent-metadata-requests-and-canonical-facts.md).

## Durable branch-head navigation

The harness presents `:tree` as prompt rewind anchors by default. Numeric
anchors are one-based user-facing prompt positions; resolving an anchor moves
the durable branch head to that prompt node's parent, so the next user prompt
replaces or branches before the selected prompt. Root/before-first navigation is
represented by an explicit durable root head, while raw transcript node
navigation is only accepted through the explicit debug node target.
Default anchors are derived from durable prompt provenance, not merely from the
folded `UserInput` node shape: visible user-originated `agent.prompt_submitted`
facts and visible queued-user `agent.prompt_steered` facts are anchors, while
injected user messages, internal prompts, compaction triggers, assistant/tool
nodes, and agent-message projections are not.
The tree numbers prompts across all branches as their nodes materialize.
A deferred steer gets the next number when its node appears, leaving existing
anchor numbers unchanged.
Anchor previews use the raw canonical accepted prompt text, never the
provider-only `<user>` projection described by
[SPEC-interactive-user-prompt-envelope](../../../specs/SPEC-interactive-user-prompt-envelope.md).
The harness selects the existing 60-scalar formatted-entry preview window from
that canonical source before presentation encoding; the fixed `user: ` prefix
consumes six scalars in this window. Within the selected window it flattens
prompt LF to one ordinary space, doubles literal backslashes, and encodes every
scalar selected by `tau_proto::requires_visible_escape` as an uppercase,
minimum-four-digit ASCII `\u{XXXX}` escape. It preserves all other Unicode and
appends `…` if and only if another source scalar exists. This transient
encoding leaves the canonical journal and provider projection unchanged while
giving interactive and headless clients the same terminal-inert notice.

Live agent-message activation is runtime-only branch ownership. Navigation to a
sibling is allowed but cannot acknowledge or scan an owed wake from the other
branch; that wake remains dormant until its branch is reselected or endpoint
lifecycle cleanup retires it. See
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

`agent.head_moved` is durable cursor state, but it is not a permanent override
over later transcript records. Agent-log replay folds head moves and
node-producing events in chronological order; every later prompt/assistant/tool
node advances the folded `AgentTree::head()`. Resume therefore restores the
conversation cursor from the replayed tree head, preserving root head moves only
until a later branch-advancing event supersedes them.

Restored background-tool interruption notices are queued by session and owning
agent. They must be folded only into the next real user prompt for the agent
whose background call was repaired, so one loaded agent in a resumed session
cannot consume or see another agent's restored background-tool notice.

Cold restore closes each unresolved foreground tool call conservatively without
redispatch. It commits one durable agent-owned `provider.tool_error` with the
restart and possible-side-effect diagnostic, then derives one harness-authored
nonsemantic `tool.error`. The durable provider error balances the provider
context and makes later cold resumes idempotent; an already repaired call
receives no second pair. Canonical terminal publication follows
[SPEC-terminal-tool-reports-and-canonical-outcomes](../../../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md).

Once the selected round closes, including through these repair errors, its
original open outer turn owes fresh inference over the committed results without
new external activation. A committed successor checkpoint or an accepted
`agent.exec_final` satisfies that obligation. After accepting `agent.exec_final`,
Tau repairs only the matching outer-turn finish during recovery. A receipt alone
never proves answer delivery. Cancellation or a finished turn must not reopen
the obligation. Recovery preserves
the captured model and branch and never redispatches completed or interrupted
tools, as required by the resumed-progress contract in
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md).

New durable agents commit `AgentStarted` as journal sequence zero before the
harness publishes their route or session membership. Loading an existing agent
into another session publishes membership but never appends a second creation
fact. A sidecar-only artifact neither reserves its id nor establishes a semantic
routing identity. Journal artifacts and retired-ID tombstones remain reservation
authority. See
[ARCH-tau-core](../../tau-core/specs/ARCH-tau-core.md).

## Navigation classification

The harness owns a daemon-lifetime mode for every loaded current-session agent.
UI disconnect preserves it; committed unload and process exit forget it. Cold restore recomputes ordinary/delegated defaults and does not
restore explicit overrides.

An authenticated visible human prompt accepted for an existing loaded target
performs an implicit absolute `active` write. Selection alone, rejected prompts,
internal or extension inputs, queue promotion, steering, and replay do not write.
The implicit value survives same-daemon disconnect/reconnect like an explicit
override, but unload clears it and cold restore recomputes the
ordinary/delegated default despite durable historical prompt facts.

Peer sends neither create agents nor change navigation mode. On cold restore,
the harness applies the normal defaults to historical peer-created agents.

A completed durable parented start-agent worker is an ordinary loaded, idle,
addressable conversation rather than work still owned by its transient request.
Warm completion detaches both tool-backed starts and explicit-parent typed
starts without a tool call. Cold restore converges on that state when the
terminal fact was persisted before detachment. The
`ProviderResponseFinished` final-status disposition must mark the response
accepted rather than challenged; old response records without that authority
fail decoding. The existing startup, outstanding-message, compaction-failure,
and user-adoption checks remain independent. Its immutable
`AgentStarted.parent_agent` creation fact supplies the delegated `active_auto`
default while historical prompt and response originators remain unchanged. A
fresh user turn cannot emit another start result or unload the worker as request
completion. Parentless non-tool typed starts remain one-shot and unloaded; peer
entrypoints retain their separate ordinary-agent lifecycle.

A durable start-agent prefix without its matching
`AgentInferenceDispatchStarted` checkpoint is not a completed worker. Cold
restore keeps its transcript inspectable but classifies any retained membership
as restored-unavailable, installs no live route or pending built-in delegate,
and never replay-dispatches the initial prompt.

## Agent roster projection

The current roster scope contains every distinct currently loaded membership id.
A current member with a non-terminating runtime agent and navigation mode is
`live`; any other current member is `unavailable`. History scope adds every
distinct id with a prior load whose composed latest membership state is
unloaded. Durable session history survives restart; ephemeral history exists
only in the validated process-local overlay.

Projection uses committed loaded and ever-loaded caches seeded before runtime
restoration and updated after membership persistence. Restore/commit failure
invalidates the projection and fails later requests atomically. The fixed entry
limit is checked before retaining a result.
The harness enriches each row from an admitted projection or an authorized,
bounded creation record. From a creation record it reports the original display
name rather than an unattributed checkpoint value. Missing, invalid, and
unreadable facts remain categorical rows. History-only membership does not
authorize a transcript load. Cold accounting uses only authorized creation
edges and accounting facts for this session. Native route reconciliation also
needs admitted delivery evidence from unloaded members: a partial restore or
an unauthorized backfill cannot establish first use. Any snapshot failure is atomic.
For live agents, the same event-loop snapshot copies the current harness-owned
work-status phase and canonical title; unavailable and unloaded rows omit it.
Live rows also carry the same harness-owned detailed turn activity as complete
agent stats snapshots. The reducer gives response generation precedence over
active manipulator or uncategorized calls, data-fetch calls, wait calls,
scheduled-timer ambient state, and idle, in that order. This transient
presentation state does not alter binary runtime state, navigation,
notifications, watch semantics, or outer-turn lifecycle.
Configured-instance Secret data is durable in persistent and ephemeral-session
modes but unavailable in memory-only mode. Its 1 MiB complete-file bound,
append denial, compare-and-swap generation, permissions, durability, and
no-follow behavior are governed by
[SPEC-extension-secret-storage](../../../specs/SPEC-extension-secret-storage.md).
