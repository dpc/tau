# SPEC-compaction-and-context-recovery: Compaction and context recovery

## Record justification

Compaction and recovery span core transcript cuts and boundaries, harness transaction/checkpoint ownership, provider execution, typed message activation, context accounting, cold restore, and CLI/model authority, so no component-local documentation can state the complete closed-prefix and recovery contract.

Changes to this contract follow
[GATE-persistence-and-extension-interface-change-approval](GATE-persistence-and-extension-interface-change-approval.md).
Standalone retry accounting, including correlated ordinals and finite-counter
safety, follows
[SPEC-provider-execution-reports-and-canonical-facts](SPEC-provider-execution-reports-and-canonical-facts.md)
and grants no new recovery authority.

Native image results stay in their closed call/result round. Background
images stay with the attributed terminal source. A replacement can retain
those messages only as exact source occurrences in order, at most once.
Durable canonical bytes replay through normal inference and
standalone compaction using the same provider converter. Provider adapters
enforce their native exact byte resource bounds independently; Tau does not
translate image bytes or patches into token usage. A compacted replacement may
summarize an old image away like any other input fact. This behavior is confirmed by
[GATE-typed-image-tool-results](GATE-typed-image-tool-results.md).

The Tau-owned summary fallback for Chat Completions, OpenRouter, and public
Responses models uses cache-aligned ordinary-prefix compaction. Its generic
profile publishes no proactive threshold; absent an explicit summary
output-token override, it inherits ordinary request output policy,
including zero meaning omission. Its narrative byte cap is an
independent resource bound. `local_summary_compaction` contains only independent
optional output-token and output-byte overrides layered over those
defaults; the selected provider-qualified model's `context_window` is the sole
context source for support and override validation. A separately
published model `max_output_tokens` narrows explicit summary overrides;
inherited output policy retains ordinary capability handling.
Removed duplicate-context and serialization-selector fields are
configuration errors with migration diagnostics. Override validation occurs
before any model publication or Ready signal. These bounds publish no proactive
threshold. Provider-native ChatGPT/Codex compaction remains preferred where
available. Other Codex models use the same ordinary-prefix summary contract,
with bounded narrative/reasoning acceptance and existing transport resource
bounds, but no invented remote output-token cap on the private Codex wire.

The compaction request lowers the selected immutable cut exactly as ordinary
inference does: the same system prompt, tool definitions, ordered typed history,
images, raw tool-call arguments, route/model fields, and configured cache
controls. Before lowering, the provider adapter requires exactly one
`CompactionTrigger` in the complete standalone context, as the sole item of the
final `UserInput` block. Missing, malformed, non-final, duplicated, and mixed
triggers reject the request. The adapter replaces that trigger with one
harness-authored System message last, inside
the registered `summary_request` family, which asks for a continuation summary
and forbids tool calls. Provisional System continuation steers use `summary_continuation`;
both follow [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
The ordinary prefix is not canonicalized, stripped, or rewritten, so a provider
may reuse the prefix warmed by ordinary inference. Cache reuse remains a
provider behavior, not a Tau guarantee.

Any recognized tool call or other known forbidden output rejects the compaction and is
never executed, including when assistant text is also present. Exactly one
nonempty bounded final assistant text is accepted, assembled from provisional
fragments under the local-summary continuation contract below. Provider reasoning may be
separately bounded and discarded; attempted tool calls, reasoning, and opaque
replay items do not become semantic history. The accepted text becomes exactly
one synthetic ToolData replacement message with a typed
`SyntheticCompactionSummary` origin. Tau stores the accepted narrative bytes
without a deterministic supplement. At prompt projection, Tau frames the
narrative as `compaction_recap` and escapes its exact closing sentinel. The recap
and locator use the accepted boundary clock. For providers without a standalone
data role, Tau sends the same framed bytes in a user carrier. Neither the
carrier nor the text establishes authority. Tau rejects a narrative as an
invalid compaction window only when its complete value is one canonical
reserved Tau provenance envelope; substrings and lexical near-matches remain
accepted unchanged. The private local narrative envelope carries that validated
text only across the extension-to-harness seam.
Before validation, local-summary sampling exposes only the existing bounded
content-free byte/timing statistics and status/activity signals at their existing cadence;
assistant text, reasoning, tool, and opaque output remain private. Invalid and
canceled attempts expose no content-bearing update. Ordinary inference streaming
and opted-in private provider debug capture remain unchanged.
The immutable cut, transaction, suffix preservation, exact-once commit, and
live/cold replay contracts remain unchanged: a committed summary is replayed
after restart without another model call. Ordinary opted-in provider debug
capture policy also applies to local compaction and remains non-semantic
observability data.
Local-summary Chat Completions requests share the ordinary Chat Completions
five-minute semantic-idle deadline and non-renewable thirty-minute absolute
deadline from backend dispatch. Newly accepted nonempty narrative or reasoning
renews idle time; content-free stream activity does not. Local-summary privacy,
cancellation, and timeout/retry classification remain unchanged.

## Recovery authority

After standalone compaction commits for a durable agent, Tau starts a
best-effort attempt to archive exactly the replaced semantic prefix in
searchable form, even without a pending inference. Tau uses the durable agent
journal rather than session storage, so this also applies to durable agents
in `tau --ephemeral` sessions. A separate durable archive-ready observation
reports the locator without changing the compaction outcome or starting inference.
Canceling inference or materializing another branch does not cancel the newest
committed archive; a newer successful boundary may supersede it.
The accepted replacement, cut, retained suffix, and provider retry authority
remain unchanged. In a separate `pre_compaction_transcript` System notice, Tau
reports the archive locator or, if a recall attempt fails, `Unavailable`.
The notice does not change replacement bytes or give historical payload text
fresh authority. Tau skips archive preparation and omits the entire notice
for ephemeral agents, including children that inherit the policy, and when
the harness is memory-only. The same exclusion applies to native inline
compaction without an exact standalone cut.

Tau derives recall from retained journal history through bounded off-loop work
under exact persistent-agent authority. After restart, Tau may rebuild recall
without repeating compaction or depending on the archive-ready observation.
On completion, it resumes only its still-owned checkpoint. The newest window has
priority over older ancestry: each manifest carries at most one direct parent
archive link or an explicit gap. Archives follow ordinary blob retention,
not durable transcript pinning; a previously reported locator can expire.
If a limit or storage failure prevents recall,
Tau preserves accepted summary progress. One absolute 30-second runtime deadline
covers preparation, including waits for journal writes and blob queueing and
work. On expiry, Tau resumes inference with an unavailable notice even if a
blocking filesystem operation is still running, retaining worker and deletion
custody until that operation finishes.

On agent or session resume, Tau must continue owed execution rather than leave
the agent silently idle behind an unrecoverable checkpoint. Tau must make
automatic forward progress when recovery is safe. When the operation's contract
prevents safe recovery, Tau must expose the blocking reason and an actionable
recovery requirement; directing the user to an unavailable retry path does not
satisfy this requirement. This liveness requirement does not authorize replay of
completed tool effects or ambiguous standalone provider work.

Once a selected foreground tool round has all its canonical results, it owes
one fresh inference until a successor checkpoint claims it or a matching
`agent.exec_final` commits. The harness can commit that event only for the exact
result of a successful single foreground exec on a user turn. The event appends
one assistant message, leaving only the matching outer-turn finish owed.
A staged request or tool receipt alone never changes recovery.
With eager terminal compaction policies, use the shortcut only if the exact
exec-source inference reported a nonzero input token count for the selected
model and that count is strictly below the smallest positive frozen turn-end
threshold across all statuses. Otherwise keep ordinary inference. A skipped
successor contributes no measurement, even if it would have reported a crossing.
Live and replayed exec answers preserve the last provider observation for normal
preflight checks on the next real request.
During cold recovery,
Tau retains the source checkpoint's model, activation cut, and open outer turn;
it must not require another user message to discover this obligation. Canonical
restart errors also close a round. Tau preserves the possible-side-effect warning
for fresh reasoning without replaying interrupted tools or recreating waits.
Finished turns, off-branch results, and existing standalone or output-length
recovery owners do not grant ordinary continuation authority. Pending results and
input wakes must settle through the ordinary dispatch pipeline, not create
duplicate successors.

For explicit ordinary provider response continuation, the harness retains the same
outer turn without inserting input. If the committed response and its deferred
tail are off the selected branch, Tau finishes the abandoned turn instead.
Returning to that branch does not restart a finished turn.
After committing a selected response, it runs ordinary
activation preflight, allowing standalone compaction before the successor
checkpoint. It does not create a settled-final eager compaction decision. Direct
successor dispatch retains the source activation cut and captured model. If
standalone compaction interleaves, its established transaction-owned cut and resume
semantics remain authoritative. Compaction does not reset the durable bound of 16
additional samplings. After restart, Tau records a canonical failure for an
interrupted ordinary checkpoint and retries with a fresh identity and committed
context, as specified by
[SPEC-provider-prompt-materialization-authority](SPEC-provider-prompt-materialization-authority.md).
Tau uses the same interrupted retry for inference after a committed standalone
success.
Running or failed standalone operations and output-length-owned checkpoints
retain their protected recovery boundaries. This behavior is independent of
message phase and does not give standalone compact responses continuation
authority.

The CLI `:compact` command is human/UI authority. The model-callable `compact`
tool is a separate self-compaction authority that roles can opt in to.
`agent_compact` is an independent role opt-in for any *other loaded agent in
the same harness session*. Enabling either tool leaves the other unchanged.
Agent ancestry, watches, message capability, role names, and knowledge of an ID
do not grant compaction authority; conversely, the binding
`agent_compact` capability does not require ancestry. Unknown, unloaded,
stopped, and cross-session targets share a non-enumerating error.

Accepted model requests are harness-owned durable facts correlated to the
originating prompt and tool call. Each carries a bounded request ID unique
within its target agent journal and immutable caller, target, model, tool-call,
accepted-head, and prompt correlation. The durable correlation identity is
therefore `(target_agent_id, request_id)`; harness-global projections must not
use the target-local request ID alone. Provider and extension input cannot
select a cut, model, or caller, and exactly one durable start or pre-start
failure may claim an accepted request. Projection exposes waiting, started
(including transaction outcome), and failed state so every crash window can be
repaired without resending ambiguous provider work or duplicating a background
completion.
Every newly selected compact cut is a provider-valid closed prefix. A tool-calling assistant
response and the one terminal results node that closes its complete function,
custom, or mixed parallel round are indivisible at this boundary. Selection
considers the whole current eligible candidate, including complete closed
activation rounds. A provisional head inside an open tool round retreats to
the preceding provider-closed boundary; an excluded round stays intact in the
suffix. Resume ownership does not impose a pre-activation content ceiling.
Immutable historical failed starts with an open prefix remain replay-valid only
so explicit recovery can supersede them at a normalized closed ancestor without
rewriting durable history.
Context-limit diagnostics are sanitized at the harness trust boundary. They
retain only bounded numeric/model/operation categories under normal session
event retention and never prompt content, provider bodies, credentials,
headers, account identifiers, or raw error prose. Provider-authored telemetry
is overwritten, and observations cannot automatically alter safety thresholds.
Chat Completions recognizes only reviewed structured context identifiers,
including OpenAI's `context_length_exceeded` and llama.cpp's
`exceed_context_size_error`; generic HTTP 400, `invalid_request_error`, and
provider prose remain ordinary request rejection rather than recovery
authority.

## Reactive capacity recovery

An ordinary inference that receives a canonical, no-output capacity
rejection may authorize standalone compaction when the captured model still
matches, advertises standalone support, and role policy permits compaction.
This includes inference resumed after an earlier successful compaction. Its
canonical terminal and recovery disposition commit before a uniquely correlated
start, preserving the owed activation without submitting it a second time.

Token-window rejection, a peer WebSocket 1009 close, and provider-local rejection
of the actual encoded request provide distinct typed evidence. Size failures do
not claim token overflow or invent usage. Accepted semantic output revokes recovery
authority, including private compact output discarded before terminal delivery.
Neither local size rejection nor 1009 authorizes an unchanged-request retry.

Before provider dispatch, the harness may also establish size rejection from
the actual encoded directed delivery. No model request or usage is attributed
to that rejection. If even a history-free ordinary envelope exceeds admission,
automatic compaction cannot repair it. Otherwise the same recovery rules
apply, with one additional stop: if a successful reactive compaction leaves
the effective oversized ordinary input identical to the input that authorized
it, do not schedule another automatic summary. Equal byte counts alone are
not identity. This stop survives replay and does not block manual compaction.

UI, self, cross-agent, and automatic standalone compaction initially select the
whole eligible provider-closed window: the installed summary, remaining
conversation, and newly committed eligible inputs. A cut never splits a
complete tool round. A canonical no-output compact capacity rejection
durably pre-mints one immediate smaller closed-prefix successor, including the
installed summary alone. Every rejection retreats until a request succeeds or
the window is irreducible. Retry attempts retain the captured model, request
ownership, and owed resume watermark. Intermediate failures do not complete an
explicit request; its first success or final failure produces one terminal.
A cut naming the installed replacement boundary selects only that replacement,
not its preserved suffix; new live fold and cold replay share this meaning.

The first successful prefix summary completes the request and preserves all
unsummarized suffix material. It does not authorize another summary merely
because a suffix remains or new input arrived. Ordinary execution supplies the
outer loop: fresh provider input usage can trigger the configured threshold,
and a fresh canonical no-output capacity rejection can authorize another compaction.
Pre-summary usage is invalidated; unknown post-summary size is not inferred from
JSON bytes or asserted to fit. Native backend summarization remains preferred,
with the existing built-in local summary implementation otherwise.

Each start, failure, replacement boundary, and inference checkpoint uses normal
atomic publication. Replay claims an unstarted retreat once, resumes ordinary
inference after a committed success without rerunning the summary, and leaves
ambiguous dispatched work blocked. Outside the local-summary output-limit and
clean-unusable-summary exceptions below, partial semantic output, cancellation,
unsupported policy, and branch/model mismatch do not grant automatic recovery.
A viable configuration assumes useful shrinking prefixes exist; fixed overhead
or an indivisible smallest prefix that the backend rejects terminates as
irreducible. There is no arbitrary successful-pass count or serialized-byte
progress rank.

A provider may record the encoded ordinary-input bytes of exactly the replaced
prefix and accepted replacement, using the same lowering on both sides and
excluding compact instructions and unchanged controls. The harness persists this
comparison with the successful boundary. If the replacement is strictly larger
and resumed execution needs compaction again, the harness stops automatic
recursion while retaining that replacement and the exact suffix. Growth alone
does not reject a usable result; equality and shrinkage remain eligible. Missing
measurements are unknown. Byte growth may stop a genuine token-triggered
recurrence but never establishes token need. The comparison follows the durable
transaction/checkpoint and usage-evidence lineage, not a global agent latch.

Actual capacity-driven prefix retreat produces one concise warning in the owning
UI transcript. Repeated retreats in the same chain share that warning, including
manual requests, local preflight rejection, and cold reconstruction.

## Manual compaction

UI `:compact` durably accepts one target-scoped manual intent. Its typed lifecycle
drives transient UI queue presentation rather than a separate success notice.
A second request coalesces without another durable fact.
The request pins the selected agent, branch ancestry, ordinary generation, and
provider-qualified model. A queued request remains eligible across consecutive
ordinary generations of the same provider retry episode, including manual
retries. A new episode invalidates that pin even within the same outer turn.
While an ordinary prompt or tool round is active, the
harness claims the request at the first provider-closed boundary: a complete
normal or cancelled turn, or a complete call/result round before post-tool
continuation inference. Already queued ordinary activation remains behind the
compaction. Model drift and sibling/rewound branch selection close the request
with a categorical pre-start failure; requester disconnect does not. The
effective role recorded at acceptance is replay correlation rather than a
separate stale-role constraint: role drift remains eligible when the target
still resolves to the captured model. Cold replay restores an unclaimed request
and permits exactly one durable start or pre-start failure.

An already committed automatic recovery chain retains priority. New proactive
work is suppressed behind a queued UI intent. Automatic success satisfies the
manual intent without redundant provider work; an automatic failure or block
permits the pending explicit request to make one manual recovery request.
Capacity rejection can retreat within that request; its first successful prefix
or final failure consumes the intent.

UI `:compact` may preempt a busy target only when its sole remaining foreground
call is the same still-installed harness-owned exact, bare, or activating-input
`wait`. The harness exclusively claims that waiter, commits one canonical
cancelled terminal with null provider output, and starts ordinary manual
compaction only after that terminal closes the complete tool round. The
compaction provider may therefore read the closed cancelled round; later
inference sees the replacement window rather than an unresolved structural
wait.

Event-loop order chooses races. A wait result, activating input, timeout, or
ordinary cancellation that settles first leaves the durable intent queued. A
compaction claim that wins excludes those wait terminals, coalesces repeated
requests, and runs before queued activation dispatch. Cancellation append
failure restores ordinary wait arbitration while the durable request remains
owed. Teardown clears only the transient waiter claim. Once
cancellation commits, provider failure, route failure, transaction
cancellation, or blocked recovery never resurrects the wait.

Harness-owned `compact` and `agent_compact` requests persist acceptance before
acknowledgement. Self requests start only from the complete tool-round
continuation gate, preserving tool-call/result adjacency. Cross-agent requests
may start for idle or explicitly blocked loaded targets and never queue behind
busy or dispatch-uncertain work. The target-scoped standalone transaction is
the provider-work authority. A self request's accepted placeholder never starts
ordinary inference. Its durable terminal produces one compact-specific internal
continuation containing bounded status and request, call, and transaction
correlation. Its model-visible projection is omitted only when that exact canonical
terminal source survives in the selected provider window. Without that source, the
compact-specific diagnostic remains visible. The continuation consumes the background
terminal, suppresses generic completion delivery, and makes the original call
unavailable to `wait`. Success continues
from the replacement window. Failure or cancellation delivers the error-bearing
terminal without dispatching ordinary inference, and leaves the matching
model/lineage visibly paused. Replay delivers a committed but undelivered terminal once and never
resends ambiguous compactor work or repeats committed delivery. An explicit
recovery creates a successor outcome and delivery rather than rewriting history.
Cross-agent `agent_compact` remains asynchronous and waitable.
Private provider diagnostics for standalone ChatGPT compaction follow the
ordinary Responses WebSocket capture contract and never become journal, event,
UI, or recovery authority.
The model-callable path accepts work only when the exact captured
provider-qualified model supports standalone compaction and its route exists.
It has no inline fallback. Provider terminal errors produce one terminal
transaction failure. Canonical no-output context rejection may authorize the
shared smaller-prefix successor, as may the narrow clean-unusable-summary
category below; other deterministic failures do not.
Before any semantic compact output is
accepted, standalone compaction uses the shared transient-failure classifier
and jittered Fibonacci scheduler with five-attempt bursts, including the
first attempt. Proven transport failures retain the same live job between bursts
with one-, two-, four-, then capped five-minute backoffs; later trusted delays
remain lower bounds. Other retry classes exhaust at the fifth total attempt
(or immediately when encountered after a transport burst).
The delayed scheduler releases worker capacity, supports cancellation and
explicit `:retry`, and does not depend on agent timers or new inference.
Backoff ownership is process-local. After restart, Tau pauses interrupted standalone work
and requires explicit recovery; it does not reclassify historical failures.
A same-event error processed before content is accepted remains
pre-progress. Except for clean completed unusable local summaries, after
semantic compact output is accepted, a later failure
discards the uncommitted output and terminalizes without automatic retry;
recovery requires a distinct explicit request. Deterministic failures,
other than the shared capacity-retreat and clean-unusable-summary cases, are terminal immediately. Ordinary
inference deliberately retains its unbounded transient-retry policy.
The Codex adapter tries native standalone compaction first for every model,
without a model allowlist. An explicit profile opt-out selects local summary
without a native attempt, disables inline context management, and removes the
native default threshold.
With native compaction enabled, the adapter serializes the first native probe
for a route/account generation. A definitive compaction-specific rejection
before accepted semantic output marks only the native route unavailable and
immediately permits one local-summary request in the same transaction. This
exact extra-attempt behavior was explicitly approved by the user. The local
attempt has no transparent repair; pre-output transient failures use the shared
logical scheduler. Cancellation and failure
after accepted semantic output never select another implementation.
An unchanged negative identity goes directly local without another native
network probe. A changed identity permits one fresh serialized native probe;
concurrent waiters retain their own transactions and select local if that probe
proves native absence. Negative evidence remains process-local. The common
standalone capability remains available, while a native provider-default
threshold is cleared. No proactive capability polling is required.
An explicit `:compact` or authorized `agent_compact` request may recover a
terminally failed standalone transaction. Its successor may preserve the
failed cut or retreat it along the same ancestor path to obtain a closed
provider prefix, but may never advance or cross branches and may not drop a
retained resume obligation. Its resume watermark must remain on the original
owed branch. Navigating away refuses supersession of that failure but permits a
fresh independent explicit transaction on the selected branch. The failed
durable start's provider-qualified model and selected-branch ancestry are the
authority after warm continuation and cold replay.
Ordinary activating input retains its existing delivery/queue durability but
cannot dispatch inference or implicitly retry a final failed episode. The
matching failed model and branch pause all ordinary dispatch, including tool,
output-length, and restored continuations, and suppress automatic threshold,
policy, and reactive recovery. Already accepted terminal/tool/background
completion obligations still settle once. Explicit UI and authorized cross-agent
requests remain recovery authorities; the paused model is not invoked to request
its own recovery. Model or branch drift permits a fresh independent transaction
without rewriting the failed history; returning to the failed model and branch
restores suppression. Only a successful authorized successor clears the matching
durable failure chain.
If an accepted same-lineage replacement has consumed the failed prefix, explicit
recovery uses that prefix's representation at the active replacement boundary.
It may not advance into the surviving suffix. This applies across model switches
without changing the failed transaction's exact-model authority or retained
resume ancestry; the other model's success alone does not clear suppression.
Live admission and cold replay use the same logical-boundary rule. The journal
schema is unchanged, but older validators cannot replay these newly legal
successors; this correction is part of the unreleased protocol 12 contract,
including relative to intermediate local protocol 12 builds.
Typed exhausted-transient and unusable-local-summary failures retain their
within-episode retry/retreat bounds. Once no durable successor remains, they
pause ordinary inference like deterministic, post-progress, canceled,
interrupted, and historical unclassified failures. Fresh ordinary terminals,
ingress, timers, queue polling, and restart cannot reset the episode. A failed
episode never resumes its owed inference merely to manufacture another overflow.
Explicit recovery starts a new episode; only a successful authorized successor
clears the matching failure chain. Existing valid historical fresh-terminal
successors remain accepted during replay, but current scheduling creates none.
The pause is derived from existing failure/model/lineage facts rather than an
independent persisted flag. UI and late/cold watcher projection expose
`blocked/compaction` with an explicit recovery action, without injecting another
prompt into the paused agent.
Grok's unary compactor retries only
proven request/body transport or absolute-deadline failures before accepting its
one complete opaque item. Unknown status/body/shape failures remain terminal.
When a failed transaction carries `resume_through`, that watermark must be an
ancestor of the successor watermark; a sibling branch with superficial
nonemptiness is invalid. Only a failed standalone transaction may be
superseded, duplicate transaction outcomes are rejected, and the latest
validated successor determines blocked, successful, and
continuation-checkpoint recovery.
Context-window rejection records may include sanitized, harness-owned
`context_limit_telemetry`. Correlation is the enclosing prompt plus exact
provider-qualified model and operation. Optional provider-reported token usage
and exact serialized transcript-delta bytes remain separate native-domain facts.
Missing, zero, stale/model-changed, or contradictory token inputs produce
`insufficient_evidence`; bytes never stand in for tokens. The record makes
advertised-limit drift observable but does not feed back into calibration.
Calibration is explicit only: operators may change normal persisted model/role
configuration (including bounded thresholds), and resetting that configuration
removes the calibration. Tau never learns or mutates provider limits from a
rejection. The durable evidence records the active threshold and the closed
chosen action (`terminal` or `reactive_compaction_planned`).

## Tool and telemetry trust boundary

Internal registration places `compact` in `compaction` and `agent_compact` in
`cross_agent_compaction`. Neither tool is enabled by default. The harness
identifies the caller from committed tool ownership, never from arguments.
Cross-agent possession authorizes any other loaded agent, but the harness
rejects self, unavailable, stopped, unloaded, and cross-session targets without
state enumeration. Watches, messages, ancestry, and
automatic-compaction role settings are not substitutes for explicit tool
presence.

The harness, not providers, owns the durable context-limit diagnostic attached
to terminal responses. Provider-supplied values are discarded. The schema is
content-free and bounded to one record per rejected prompt: model id, operation,
optional provider token counts/window, optional exact serialized
transcript-growth bytes, active threshold, closed policy/eligibility/action, and
a closed observation enum. Each field is absent only when its own exact
authority is unavailable. A categorical observation requires a positive
advertised limit and nonzero provider input usage. Raw prompts, errors, response
bodies, headers, accounts, and endpoints are excluded.
Normal session/event retention applies; watcher snapshots do not duplicate this
record. Evidence never automatically lowers limits or thresholds.

## Recovery eligibility boundary

Reactive context recovery never trusts provider prose or a provider-authored recovery decision. Eligibility uses the closed failure category, an empty output set, harness-owned prompt operation/model routing, durable activation cut, advertised model capability, and role policy. Watchers receive only the existing sanitized `recovering_context` state; prompt bodies and raw provider errors are not included.

Provider-supplied recovery disposition remains observable on the committed report
but is unconditionally cleared and rederived by the terminal pipeline before
canonical publication. Any accepted streamed semantic output makes the response
recovery-ineligible. Cancellation durably terminalizes an active reactive
compaction transaction. The report boundary is specified by
[SPEC-provider-execution-reports-and-canonical-facts](SPEC-provider-execution-reports-and-canonical-facts.md).

## Harness dispatch refinement

Standalone compaction is transaction-driven rather than inferred from a
transcript-tail trigger. A durable start captures an immutable branch cut plus
the pre-minted compact prompt id, provider-qualified model, and standalone
operation. The successful boundary repeats this harness-stamped tuple; core
accepts new boundaries only when all six transaction/cut/suffix/prompt/model/
operation fields are present, the transaction resolves its start,
cut/prompt/model/operation match it, operation is standalone, `suffix_end`
equals the boundary parent, and cut is its ancestor. Missing fields, unknown
transactions, mismatches, and duplicate outcomes are rejected identically
during decoding, live validation, and replay; Tau does not migrate or infer
ownership for obsolete boundary shapes. Runtime
connection ids are deliberately not persisted:
they identify a daemon incarnation rather than durable provider work.
Only the start's post-commit reaction materializes one cut-local compact request
with that exact prompt id, provider-qualified model, operation, model parameters,
tool surface, accounting identity, and synthetic trigger. The harness then
completes bounded admission of the compact `agent.prompt_started` fact; only that fact's
one-shot live post-commit continuation may deliver the full request to the
selected provider. Mutable `:model` selection applies only to future work; it
cannot rewrite a committed start. If the captured model route disappears, the
transaction durably fails before any provider request is delivered. Success installs a
cut/suffix-bearing boundary so facts
committed during compaction survive after the replacement window. Terminal
failure records a safe durable category, pauses ordinary inference, and leaves
the agent addressable for queued input and explicit `:compact` or authorized
`agent_compact` recovery. Self/manual, cross-agent, side-agent, and reactive-overflow
failure handling settles owed completion at its owning durable boundary before
retiring runtime transaction ownership. The durable failure still pauses
ordinary inference; replay reconstructs the same result without redispatching
the terminal request. Manual failures and cancellation have the same stop policy
even below an automatic threshold. Pre-start request rejection does not invent
a failed standalone transaction.
Inference resumes only after a durable dispatch watermark commits.
While that checkpoint is interceptable or waiting to persist, an explicit
`AwaitingCheckpoint` runtime state blocks every ordinary dispatch path.
Inference checkpoints carry required provider-qualified model, operation, and
activation cut alongside their prompt ID, optional standalone transaction
owner, and transcript head. Missing ownership fields are invalid and receive
no migration or inferred defaults. A continuation for a successful
standalone transaction is accepted only when its model name matches the start
model name, its operation is inference, and its activation cut matches the start
cut. Core rejects incomplete or transaction-mismatched ownership correlations. The
compaction request and replacement retain their producing concrete model.
At successful compaction, a retained provider alias selects the destination for
the new context; the successor checkpoint may therefore name a different
provider for the same model name. The requested alias and loaded-context choice
remain runtime-only. Ordinary turns do not rerank quota, and failed or rejected
compactions do not replace the context's selection. Provider-owned opaque
replacement admission still follows
[REQ-best-effort-provider-switching](REQ-best-effort-provider-switching.md);
selection does not authorize migration, stripping, fallback, or extra paid work.
The
checkpoint post-commit continuation uses that exact model for prompt
materialization regardless of later selection changes; provider delivery still
requires the matching admission-complete `agent.prompt_started` fact and its one-shot
live continuation. An unavailable route is durably terminalized before remote
send. It acknowledges
only materialized typed-message wakes on that branch, including sequence-keyed
canonical agent-message wakes governed by
[SPEC-agent-message-delivery](SPEC-agent-message-delivery.md), through the
watermark. Replay folds transaction outcomes and inference
responses in core; an uncompleted checkpoint initially restores as dispatch-uncertain.
For ordinary cold owners and inference owned by a succeeded standalone
transaction, Tau then commits an explicit interrupted failure before fresh
dispatch. Tau keeps the committed replacement authoritative and does not
recompute it during this repair.
Running or failed standalone operations and output-length lineage remain protected.
This materialization gate is governed by
[SPEC-provider-prompt-materialization-authority](SPEC-provider-prompt-materialization-authority.md).

If persistence rejects a completion-bearing steer after successful compaction,
the harness retains the exact interceptor-approved failed event, untouched
remaining steer suffix, and transaction ownership while the transaction remains
Running. Owning-branch retry recommits that approved event without rerunning its
completed interception chain, then sends only the untouched suffix through
ordinary publication and interception. If persistence rejects its continuation
checkpoint, the harness retains the exact `AwaitingCheckpoint` tuple. Neither
path retries off branch: owning-branch reselection republishes one exact suffix
or checkpoint, and ownership transfers only after the durable successor commits.
In-flight attempt markers are ephemeral and clear on every noncommit.
Agent unload or final shutdown may destructively cancel an already-delivered
interception request for a checkpoint or completion envelope. The registration
then remains installed but its connection is bypassed until exactly one stale
reply is consumed; registration replacement, indefinite suspension, and
disconnect reset follow
[SPEC-tau-harness-event-processing](../crates/tau-harness/specs/SPEC-tau-harness-event-processing.md).

Crash recovery after a successful compaction but before its continuation
checkpoint retains the transaction's exact model, cut, and owed transcript
watermark in `AwaitingCheckpoint`. Provider snapshots may arrive in stages.
The final pre-Ready snapshot determines presence; a model advertised by any
earlier staged snapshot and omitted by the final one counts as explicitly
removed. A model absent throughout staging remains unresolved until discovery
completes. Intermediate absence cannot suppress final captured-model presence.
Discovery completion, or an explicit removal from the model's prior provider
snapshot, is authoritative:
the harness commits one fully qualified checkpoint and either dispatches its
captured route or durably terminalizes it through the normal unavailable-route
path. Current role or `:model` selection never substitutes another model.

Canonical submitted, injected, and steered transcript facts carry a
harness-owned `inference_activation` bit. Typed pending-prompt provenance—not
prompt text or peer input—decides the bit: active work is true, while passive
background and restore context is false. Interceptors may rewrite sanctioned
text but cannot change the bit. Missing legacy fields deserialize false.
Replay considers only true facts after the last completed checkpoint; an
uncompleted checkpoint is never resent. Tau records a failure for cold ordinary
inference and retries with a fresh checkpoint. It applies the same repair to
inference owned by a succeeded standalone transaction, retaining the captured
model and open outer turn. Output-length lineage remains uncertain, including
post-compaction descendants.
Authenticated HumanUI supersession applies only to ordinary inference-owned
uncertainty. A standalone-compaction transaction-owned checkpoint remains
excluded from the ordinary Stale supersession path; cold recovery instead closes
its inference with the canonical interrupted-error obligation. A crash after that
terminal and before its fresh successor retains the obligation without duplicating
the old terminal, outer turn, compaction, or completed tools.

Committed compaction replacement windows contain the provider items that the
compacting request actually consumed. Replay does not reinterpret or rewrite
those materialized items when a later release changes source-based presentation.
Replacement text never inherits background-result envelope authority from copied
bytes; only a retained suffix node whose committed source fact carried the typed
background-completion kind keeps that replay-derived authority.
Provider-authored opaque `Compaction` items are valid members of a nonempty,
structurally closed standalone replacement window and retain their raw replay
JSON. Cross-provider materialization must not discard an incompatible opaque
replacement; it refuses the request under
[REQ-best-effort-provider-switching](REQ-best-effort-provider-switching.md).
Portable textual replacements remain usable across providers.
Every completed or durable opaque provider item carries required raw JSON
that parses to the same semantic value as its structured value and whose
provider `type` matches the outer reasoning, compaction, or unknown-item family.
Missing, malformed, kind-mismatched, and semantically contradictory input fails
validation; Tau neither synthesizes a legacy representation nor uses one
representation as fallback for the other. Harness-authored `CompactionTrigger`
items, malformed messages, and
open, duplicate, or otherwise incomplete tool rounds remain invalid. A standalone
terminal commits a replacement only on `EndTurn` with neither provider error nor
typed failure; error and typed failure take precedence as provider failures.
The canonical `agent.compacted` boundary may carry provider-reported compact
request input and output token counts. The output count measures generation of
the compact item, not the resulting context, and remains accounting/debug data
rather than a user-facing after-size. Continuation `prompt_sent_tokens` measures
that later request, not a same-snapshot compaction effect.

The optional `effectiveness` record compares four token estimates: prefix and total
before compaction, and replacement and total after compaction. Both sides use the
same provider-projected history through the accepted boundary's `suffix_end` and
the same frozen ordinary system/tools recipe from its compact prompt. The prefix
includes any earlier replacement. The replacement estimate uses the new
replacement's installed role and framing.
Compact triggers/instructions, later recall notices, arrivals after the boundary,
and recipe refreshes cannot enter only one side of this comparison. Arrivals
already retained at the boundary belong to the unchanged suffix on both sides.
The record stores four optional scalar token estimates and a versioned estimator
identity with the boundary; replay never recomputes them. The UI marks estimates
with `~` and absent/unsupported values with `?`. Provider usage never overwrites
these estimates merely because it belongs to the same transaction.
Local accounting failure cannot reject a valid replacement, retry paid work,
or establish recovery authority. No counting request or extra disclosure is made.
These content-free fields never become scheduling authority; absent provider
usage remains absent and ordinary-input byte-growth policy is unchanged.
The accounting fields accept only numeric token counts. The removed
`{tokens, provenance}` representation fails decoding when used under a current
field name. The removed `compacted_input_tokens` alias follows the schema's
normal unknown-field handling, so a record containing only that old output
field loads with output accounting absent. Current records encode
`original_input_tokens` and `compaction_output_tokens`. Because the fields live
on the at-most-once boundary, live publication, late catch-up, and cold replay
expose the same values without publishing the private standalone response.
Rejected terminals retain the transaction cut/resume and context/cache baselines,
while their report/accounting behavior is owned by
[SPEC-provider-execution-reports-and-canonical-facts](SPEC-provider-execution-reports-and-canonical-facts.md).
Typed suffix facts use the current projection, so a historical raw user prompt or
`<tau_message>` may coexist with newly projected `<user>` or external `<message>`
items across the compaction boundary. New compactions preserve their actual
provider-visible input. See
[SPEC-interactive-user-prompt-envelope](SPEC-interactive-user-prompt-envelope.md)
and
[SPEC-external-message-reports-and-facts](SPEC-external-message-reports-and-facts.md).

ChatGPT v2 represents the exact compacted prefix by full replay or a matching
live ordinary response plus the unsent suffix, then sends a final
`compaction_trigger`, accepts exactly one provider compaction item followed by
`response.completed`, and installs exactly that validated opaque item as the
replacement window. It copies no item from the compacted prefix. The existing
harness cut remains the sole owner of the exact ordered suffix, including facts
accepted while compaction runs. Invalid output or failed validation installs
nothing.
Outside the Tau-owned cache-aligned summary exception, a standalone provider
request is logically self-contained and its
ordered provider output remains the canonical replacement window without
pruning or reinterpretation. The default Tau-owned local compactor turns
one bounded assistant final text into exactly one synthetic ToolData checkpoint
message. Tau adds the frame at prompt projection.

Cold agent rehydration restores the latest ordinary durable assistant
observation on the selected branch and never crosses a later compaction
boundary. Missing or zero usage on that newest response blocks fallback to an
older count. The producing prompt id and model travel with nonzero runtime usage
until provider model discovery can validate them against the agent's resolved
model. Live navigation performs the same selected-branch derivation and
publishes the complete reconciled context facts. Proactive scheduling and
context-limit telemetry share that ancestry/newest decision and decline evidence
when branch ownership cannot be established. Accepted compaction and explicit
model changes clear the observation. Live navigation and cold rehydration
therefore make the same exact-evidence decision.

Typed image tool results remain canonical replay content until a compaction
replacement window omits them. The history quota counts only inline image bytes across
the agent's complete append-only history, including branches and replacement
windows; appends above the 128 MiB per-agent bound fail before persistence.
Canonical replay reads prepared references without accessing the filesystem.
The pixels can expire while those references remain in history.
Agent-record writes must also satisfy the loader's 64 MiB encoded-record bound.
Provider request lowering independently enforces its raw-image and data-URL
aggregate limits.

Configured automatic-compaction boundaries may be an absolute used-context
`threshold` or a remaining-context `reserve`, but never both in one policy.
Reserve resolution uses the selected provider-qualified model declaration's
legal input boundary and computes the exact threshold as
`input_token_limit - reserve`. This boundary is the smaller of `context_window`
and a published `max_input_tokens`; omission falls back to `context_window`.
Zero reserve selects the full input boundary; equality resolves to zero and therefore
does not create the nonzero proactive scheduling authority required above.
Larger reserves fail explicitly instead of saturating, and unavailable model
metadata cannot be replaced with a provider default or guessed window.

Named automatic-compaction policies are harness-scheduled standalone policies.
Explicit resolved boundaries do not depend on native or standalone capability
metadata: configuration decides when, and the adapter chooses how. All existing
usage, model, lifecycle/status, closed-cut, and transaction gates
still apply. A `provider_default` policy without a numeric provider default
remains boundary-less. Built-in providers own native or local lowering; an
external extension must implement the common standalone operation itself.
The harness does not manufacture provider wire requests for an extension that
rejects that operation.
The built-in named `default` policy runs at `before_inference` at the
adapter-published context-limit-safe threshold. Other named policies augment it;
only disabling `default` or legacy replace-all disabling removes that safety
policy.

Protected proactive scheduling requires a nonzero provider-reported input count
from an accepted ordinary request for the same selected model, at or above the
selected exact `TokenCount` threshold. The durable start
records the exact provider prompt, count, threshold, and threshold source. Core
reconstructs and validates that evidence on replay. Transcript growth,
replacement output, serialized bytes, image dimensions, and local summaries
never supply or extend token authority. Tau does not block ordinary inference
when provider usage is missing or zero. After successful proactive compaction,
Tau resumes any owed inference; it does not remeasure usage locally or
schedule a second pass on its own.
Exact serialized transcript-growth bytes remain independent telemetry.
Explicit manual recovery without a queued request uses the `manual` trigger.

Tau dispatches the full selected closed prefix first. Complete tool call/result
rounds and each replacement remain indivisible. The provider's canonical
token-capacity rejection can authorize retreat. The durable start records `cut`
and `resume_through`, so success installs `compact(P)`
followed by the exact logical suffix. The durable start's publication parent
anchors its active window independently of `resume_through`, which records only
whether inference is owed. Idle explicit requests therefore retain the installed
replacement even when their logical suffix cut physically predates it.

A canonical typed, no-output `context_window_exceeded` terminal authorizes
automatic capacity retreat. Its failure record pre-mints one successor at the immediate
previous useful provider-closed cut, including a replacement-only prefix.
Each rejection strictly retreats; the first success returns to ordinary
execution, which alone supplies fresh evidence for another compaction.
This method also applies to explicit requests. Generic provider failures,
cancellation, route loss, and irreducible history terminalize without automatic retry.

A clean completed Tau-owned local summarizer that emitted only bounded private
reasoning or empty/whitespace narrative reports `local_summary_unusable`, not
generic request rejection. Chat Completions, public Responses, and the Codex
local fallback share this authority. Invalid role/tool/output shape, byte-limit
violations, cancellation, native compaction, and partial-stream errors do not.
The private draft is discarded; reasoning never becomes a replacement summary.
The canonical output-free terminal commits before its failure record, which
pre-mints a strict predecessor using the same closed-prefix machinery as capacity
retreat. Four successors may be authorized by this category per episode.
Core derives that allowance from committed predecessor links across capacity
retreat and same-cut output continuation, so mixed chains and restart cannot
reset it. Capacity rejections do not consume the allowance; existing transport
and length limits remain independent, not a five-paid-call total.
Exhaustion or an irreducible prefix produces one final failure without losing the
suffix, request ownership, captured model/branch, or owed resume watermark.
Only explicit recovery starts a new episode after final exhaustion; polling,
ordinary terminals, and ingress do not. Historical generic failures are not reclassified.

`before_inference` policies otherwise retain the deferred runtime behavior above.
Opt-in `outer_turn_starting` policies join that same deferred selection only
when admitted work has no open or finish-pending canonical outer-turn owner.
They run lazily before the new turn's first ordinary inference, not on the
previous finish or on same-turn tool, output-length, or restored continuations.
Matching start and before-inference policies coalesce into one protected
threshold-evidence transaction. Successful compaction proceeds to its owned
inference without another policy pass. Selection uses the last runtime work
status before the new inference; it neither resets nor persists that status.
If the prompt does not permit status trailers, this pre-inference checkpoint
matches `working`.
Queued or coalesced work becomes eligible only when it actually starts a new
outer turn. Existing admission, cancellation, rejected-publication, and recovery
ownership applies unchanged; a dispatch attempt is not a new turn.

An opt-in `idle` policy uses the committed live outer-turn finish and its
logical status (`done` when trailers were unavailable). The harness sets an
agent-local monotonic deadline from the shortest eligible positive delay.
At expiry it rechecks exact usage, status and eligibility, then combines due
matches into one compaction at the lowest threshold. Intervening work
(including queued input), a head or model change, competing compaction or
recovery, unload or restart discards the opportunity. The harness records no
durable finish decision, keeps no session alive for the timer, and does not
catch up on missed deadlines.

The protected threshold-evidence start carries no inference obligation. If
publication rejects the start, the harness owes no retry. Once the start
commits, the usual standalone recovery rules apply and later input queues as
usual.

`outer_turn_finished` policies that match the logical terminal status coalesce
into one `automatic_compaction_decision` on the final canonical
`provider.response_finished`, or on the harness-authored canceled
`agent.prompt_terminated` when no provider response exists. The decision persists
one transaction identity, outer-turn identity, resolved model, and lowest matching
resolved threshold; its rule names and general work-status state remain
runtime-only. A response's assistant node supplies its exact cut; a canceled
prompt termination uses its durable parent because it appends no transcript node.
The matching `agent.outer_turn_finished`
references and makes the decision runnable, and exactly one
`agent.standalone_compaction_started` with `automatic_policy` claims it.

Replay repairs terminal decision -> outer-turn finish -> protected start without
reconstructing work status. A rejected append retains the same authority. A
selected sibling before start durably closes the decision as `stale_branch`
without provider work; descendant input remains suffix data. Eager authority,
an active transaction, and a blocked transaction suppress deferred fallback.
Reactive context-overflow authority and an inline compaction boundary suppress
eager decision creation at that terminal.

Named context-size alerts are advisory and independent of automatic compaction.
They use provider-reported input-token usage from successful completed ordinary
inference that did not itself install an inline compaction boundary. Failed and
compaction responses do not create alert work, and any compaction boundary resets
runtime crossing eligibility with the rest of context accounting. Their
configured internal prompt does not itself authorize or initiate compaction. The
default text is “Context usage has crossed the configured alert threshold.”
When the prompt reaches the agent, its existing durable submitted or steered
fact carries the `context_size_alert` internal kind. UIs render that fact in journal order as
a `□ <exact configured text>` notice in the dedicated internal-notice style
during live delivery and replay.
Crossing, queued-delivery, and one-shot suppression state remains runtime-only;
cleared alerts do not gain synthetic history.

Output-length continuation and context recovery have separate authority.
Compaction output never creates ordinary-inference output-length eligibility, and a `Length`
terminal never masquerades as context overflow. If the reserved successor
receives the existing eligible no-output context-window rejection, reactive
compaction may run under its existing one-shot rules, but the outer turn's
output-length budget remains spent until a successful selected-branch ordinary
inference response commits an accepted foreground tool round. Compaction,
prompt counts, tool results, and off-branch responses do not rearm it; a later
`Length` before that action boundary is terminal incomplete.
When the reserved successor is context-rejected, its canonical response carries
only `recovery_disposition`; it does not also claim an output-length terminal.
The exact inference checkpoint owned by the successful reactive-compaction
transaction remains in the original output-length lineage and may publish its
terminal. Unrelated descendants cannot claim that lineage.
Compaction and cold context reconstruction replay retained full reasoning plus
the exact internal continuation steer; summary-only reasoning never becomes
continuation authority.

Canonical public Responses `max_output_tokens` incompletion is the existing
`Length` terminal. Ordinary inference preserves validated partial prose,
reasoning, usage, and response identity, never executes a truncated tool call,
and never retries the unchanged request. A reasoning-only response whose
provider-native reasoning is replay-safe may claim the existing single bounded
output-length continuation; prose or tool output cannot. Standalone compaction
preserves the incomplete terminal for accounting but never splices its partial
window or retries it automatically. Unknown incomplete reasons remain provider
failures.

Chat Completions local summaries separately continue clean output-limited
attempts containing replayable full reasoning or assistant narrative fragments.
Each durable failure retains only that attempt's provisional output and
pre-mints one same-cut successor; repeated eligible hits have no separate attempt
budget. Empty or unsupported output grants no continuation. Original context,
excluded suffix, captured model, owner, and resume obligation remain unchanged.
The materialized provider request preserves per-attempt assistant response
grouping and interleaves the exact harness-framed internal continuation steer.
Only a successful terminal publishes the byte-exact concatenation of narrative
fragments, without inserted separators or deduplication. An empty final fragment
is valid when the assembled narrative is nonempty. The configured narrative and
reasoning byte bounds apply separately across the retained chain; reasoning
never becomes the accepted summary.

A canonical no-output context-window rejection of that continuation discards
the entire provisional chain and retreats to the immediate previous eligible
provider-closed original cut. Cancellation, stale branch, other failures, and
started-request interruption do not authorize continuation. Each failure commits
before its successor start; restart repairs an unstarted reserved successor
once, without repeating an already started provider request. Intermediate
attempt failures leave the overall manual/tool request pending. Every durable
output-limit hit warns in the UI, including empty and noncontinuable hits, without
attributing the cap exclusively to server configuration.

New or reframed free-form payloads in the shared generic user-role text carrier follow [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
