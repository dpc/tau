# ARCH-tau-ext-provider-builtin: tau-ext-provider-builtin architecture

`tau-ext-provider-builtin` is Tau's built-in provider bridge. It resolves an
immutable credential-free settings snapshot and runtime Secret RPC credentials, publishes locally usable models, receives
model-visible prompt and tool context from the harness, invokes external model
services, and reports provider execution through Tau protocol events.

Typed prepared-image references resolve before shared prompt backend dispatch
and the separate cache-prewarm entry. The normal input loop demultiplexes exact
Blob request IDs alongside image-tool uploads; workers use the established
bounded downloader and validate actual media before adapter lowering. A shared
process-local LRU retains at most 64 MiB and 64 entries of digest-verified encoded
bytes, not pixels, tokens or embeddings. Eight distinct downloads and eight
pending RPCs have independent bounds; concurrent same-key consumers share a
fetch. Each consuming request has a non-renewable 30-second local resolution
budget and retains its existing cancellation source. Internal cache/RPC waits
use coalesced completion and cancellation notifications with absolute deadlines.
Local RPC admission overload fails immediately. Only external Blob Busy uses
25-millisecond retry backoff: the service exposes no capacity notification, and
cancellation interrupts that backoff under the original deadline.
Pending canceled allocations remain bounded until late cleanup or
transport closure; unconsumed Open replies own best-effort Close.

Ordinary, native compact, local-summary and warm-prefix requests share resolution.
Only a private attempt copy becomes inline; retained retries keep their original
references. Every occurrence checks its own size, MIME and dimensions. Existing
adapter capability checks and raw/data-URL request budgets still apply unchanged.
The exact selected route's existing image capability gates resolution; text-only
routes retain explicit omission without fetching or exposing references.
Grok's native opt-in covers paired results only. The worker strips background
fetch authority on its private copy before resolution.
On confirmed absence, the provider replaces the image with a plain unavailable
marker in that tool result. For exec it preserves text and siblings, replacing
only the missing slot with a numbered marker. Other lookup failures or corrupt content produce
one correlated non-retryable request failure
(or prewarm failure), with cancellation precedence, before backend work. Cache
hits are not durable-store health checks. Opaque JSON is not scanned. Durable
persistent harness invocations can emit references; ephemeral/memory-only
invocations retain their inline representation.

The dedicated inspection branch validates supplied credential-free profile files
and constructs candidate model metadata before operational runtime construction.
It neither hydrates credentials nor initializes network policy, workers, quota
or model publication. Ordinary startup continues to require its existing
credential acceptance before publishing usable models. See
[SPEC-extension-declaration-inspection](../../../specs/SPEC-extension-declaration-inspection.md).

## Nested provider access

Nested Tau instances and other software, including clients under evaluation,
can call a provider export using the exported provider's protocol. Clients
can connect to the first publisher or reach it through a re-export. Each
publisher owns the grant and meters traffic at its hop. Only the publisher
that owns the account supplies its credentials.

The ChatGPT WebSocket relay checks requests against the grant and forwards
accepted request text unchanged. The backend validates the prompt.

## Ownership boundaries

Public `chatgpt_plan` profiles use `tau-provider-chatgpt` for independently
issued OIDC registrations, scoped rotating credentials, account model discovery
and restricted public Responses lowering. They never reuse legacy Codex auth.
Finite prompt workers coordinate renewal with crash-released locks under the
existing Configure instance-state root; all credential bytes still pass through
main-loop Secret RPC. The lock and Secret roots have the same state/instance
ownership, and aliases of one credential share a lock. The extension publishes
complete replacements with CAS and retains workers through accepted rotation.
The shared SSE adapter validates output, but the plan route requires canonical
completion and terminalizes inference failures without automatic replay or
billing fallback. Other providers retain their existing policies.

Native `grok` profiles use `tau-provider-grok` for device OAuth, typed rotating
credentials, setup-time language catalog discovery and xAI request policy.
The extension retains same-generation refresh workers and mediates their
bounded read/CAS/reload callbacks through existing main-loop Secret RPC. It
adds no operational filesystem access or harness-extension schema. Single-flight
is process-local; cross-process duplicate exchanges or crash-before-save may
require login. Exact HTTP 401 is a private finite-attempt fact consumed only by
native OAuth routing; generic Responses behavior remains unchanged.
The shared public Responses adapter supplies finite SSE, validation, and
output sampling for Grok inference. Native standalone compaction uses xAI's
separate bounded unary endpoint and the same private diagnostic policy. See
[`tau-provider-grok`](../../tau-provider-grok/README.md) for capabilities and
unverified live-subscription limits.

ChatGPT profiles declare a scoped ordinary `generate_image` tool unless the
profile explicitly opts out.
`image_tools` owns availability preflight, selected-profile credential resolution,
bounded call admission, cancellation, sequential original downloads and correlated
blob upload on the main loop. Optional ordered blob attachments select
editing; omitted or empty attachments preserve generation. Tau verifies input
transfer size, digest and Close before resolving selected-profile credentials.
The Secret read stays on the live call so cancellation and the overall
deadline can revoke dispatch while the reply is pending.
The backend worker validates static PNG/JPEG/WebP originals under finite
byte/decode budgets, then performs one finite Images request and returns
original PNG bytes privately. It does not save files, publish events, or retry
generation or editing. Pending Open and Begin requests retain admission slots after
cancellation until their reply or connection closure. Late allocations trigger
best-effort Close or Abort. Canceled workers retain slots until completion.
A valid, matching Blob `Busy` reply means storage refused the RPC. The caller
can retry just that RPC within the original call's bounded retry budget.
Other blob failures end the call without account fallback;
publication racing cancellation may leave a shared original. See
[SPEC-shared-blobs](../../../specs/SPEC-shared-blobs.md) and
[SPEC-tool-declarations-and-canonical-state](../../../specs/SPEC-tool-declarations-and-canonical-state.md).

Tau loads credential-free profiles as a disjoint union from XDG config and state
at `providers/<extension>/` and `provider-state/<extension>/`, respectively.
Each `<namespace>.json` profile's serialized kind
selects its backend family. Typed credentials live separately in the selected
extension instance's Secret scope under a stable opaque profile credential
identity. A profile namespace rename changes only its filename, preserving the
credential identity and raw settings bytes. ChatGPT profiles use the
model matrix and finite inference facade owned by `tau-provider-codex`; Chat
Completions and OpenRouter profiles use the Chat Completions backend. Generic
public `responses` profiles use the separate API-key Responses backend with
per-profile HTTP/SSE or WebSocket transport and always fully replay their typed
transcript. This public WebSocket route remains separate from private Codex and
OpenAI Realtime. Every public Responses wire attempt has bounded
request/connect/header work and a separately bounded SSE/WebSocket stream;
semantic output may renew only stream-idle time, never its absolute lifetime.
The
extension owns immutable startup-profile resolution, model publication, event ordering,
public response sampling, logical retries, cancellation, and supervised prewarm
work. Backends return typed outcomes and never serialize harness frames.

Chat Completions, OpenRouter, and public Responses models use the shared
Tau-owned cache-aligned local summary fallback when they lack provider-native
compaction. It preserves the ordinary provider request prefix and appends the
harness summary instruction last. Its generic profile publishes no proactive
threshold; absent a summary output override, it inherits ordinary request output
policy, including zero meaning omission. Its narrative byte bound
remains independent. `local_summary_compaction` contains only optional,
independent output-token and output-byte overrides. Resolution uses
the selected model's `context_window`, then narrows explicit summary output overrides
against a published `max_output_tokens`; startup rejects obsolete duplicate-context
and serialization-selector keys, or limits that exceed their owning boundary,
before publishing any model. ChatGPT/Codex continues to prefer unchanged native
inline or standalone compaction.

Chat Completions routes select cache-usage parsing only through their serialized
compatibility capability. A selected cache schema requires streamed usage, so the
adapter sends its existing `stream_options.include_usage` request member rather
than relying on an undocumented terminal chunk. OpenRouter's built-in and
discovered route capabilities select its documented OpenAI-compatible
read/write counters and streamed usage, but publish no cache contract or
cache-control request behavior. OpenRouter can select a different upstream
provider for a request, so its counters cannot establish an upstream cache
mechanism, residency, privacy posture, renewal operation, or lifecycle.

OpenRouter model discovery maps exact `supported_parameters` memberships rather
than assuming the normalized Chat Completions shape is universally native.
`tools`, `tool_choice`, and `parallel_tool_calls` remain independent; parallel
support additionally requires tools. Missing or empty metadata grants no
capability. The persisted discovery cache is versioned so rows written before
exact capability metadata cannot regain legacy Function support while offline.
Tau does not force strict OpenRouter parameter routing.

Chat Completions compatibility also owns the exact non-empty portable cut-point
mapping of published reasoning efforts and OpenAI-compatible, extended-literal,
or omitted wire lowering. Omitted lowering publishes one exact effective effort
while relying on the server's fixed default. Model-level compatibility, when present, fully
replaces rather than merges with provider-level compatibility as one complete
route contract. The same contract selects which assistant reasoning aliases
semantic transcript replay emits. Routes whose templates allow system authority only initially
set `single_initial_system_message`; the adapter then rejects later System and
Developer transcript messages before network dispatch.

ChatGPT, public Responses, Chat Completions and OpenRouter profiles also freeze `cache_diagnostics: off|metadata`
at configured startup, with metadata enabled by default for persistable inference
and standalone compaction. Native Codex standalone compaction also has scalar coverage.
Credential reload and subsequent initialization cannot change this selection.
It does not disable or opt in existing default-on exact captures. Public
Responses forwards its owner-supplied provider attempt only as local diagnostic
correlation. Chat Completions local summaries preserve their existing scheduler
ordinal; public Responses local summaries keep logical attempt null. These
adapter attempt ends precede extension-owned final narrative validation and do
not claim canonical compaction success.
Entered Codex prewarm/cache-refresh backend calls have scalar operation coverage:
prompt attribution and logical/harness-attempt ordinals are null, both exact-body
capabilities are false, and available parsed counters never become canonical usage.
Explicit refresh preserves its existing operation ID through local worker inputs;
ordinary prewarm receives a random operation-local ID. The summary follows the
backend result after socket publication, not a later worker deadline override or
authenticated harness terminal. Pre-backend profile/cooldown/supervisor rejections
and other adapters remain outside coverage. These observations do not change
refresh eligibility, preemption, scheduling, repair or lifecycle authority.
The executable passes its existing build identity in process, never through
prompt/configuration IPC.

The harness passes its startup code-mode policy in the built-in provider's
private Configure payload for runtime use and inspection. Each private ChatGPT
namespace applies the same ordered rules to its own resolved
`<provider>/<model>` string. The [Codex adapter](../../tau-provider-codex/specs/ARCH-tau-provider-codex.md)
uses that result to select the Responses surface for the exact model. Model
publication, prompt handling, prewarm, retry, and quota resolution all use that
surface. Credential reload and OAuth refresh preserve the selection.

All built-in ChatGPT models support standalone compaction. The Codex adapter
tries native compaction first for every model. In a direct or forwarded profile,
set `native_compaction: false` to skip the native attempt and use local summary.
This setting also disables inline context management and omits the native
provider-default threshold.
Generation-scoped negative native evidence clears only the native
provider-default threshold, not common standalone support. Definitive native
absence before semantic output permits one local request in the same
transaction; cancellation and post-content failures do not. The extension
performs no capability polling or model-refresh loop.

The main runtime loop owns ChatGPT quota profile epochs and reconciliation.
Prompt workers only report normalized observations through the worker channel;
quota failures neither delay inference nor consume prompt retry budget. This
follows
[GATE-provider-quota-pacing](../../../specs/GATE-provider-quota-pacing.md).

## Provider and credential boundary

External provider responses are untrusted prompt-surface data. Streamed text,
reasoning, tool arguments, and custom-tool input must not be copied into
notices, traces, or final transcript rendering. Codex retry status may carry
only its opaque, single-line, bounded `RedactedProviderDetail`; the extension
cannot construct one from raw error display. Public response stats are
content-free, prompt-local transport metadata; the extension owns their sampling
and the harness validates and broadcasts them under
[SPEC-provider-response-streaming](../../../specs/SPEC-provider-response-streaming.md).
Provider execution output uses transient `_reported` events, from which the
harness derives canonical facts under
[SPEC-provider-execution-reports-and-canonical-facts](../../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).

The provider boundary cannot authorize transcript mutation or compaction.
Built-in providers may classify a context-window failure, but the harness clears
provider-supplied recovery claims and independently derives recovery eligibility
from its prompt, model, operation, policy, and branch state.

Each `ChatGptPromptExecutionContext` receives the harness-owned one-based attempt
ordinal. Every logical successor has a fresh APID within the same episode;
manual retry preserves the cumulative failure count. Transparent WebSocket
repair increments only the per-attempt
wire-dispatch index. The extension does not add provider detail to
`ProviderRetryStatus`, watcher state, agent messages, durable terminal facts, or
restore journals. When the harness classifies a configured ChatGPT OAuth Secret
as `NotFound`, the initiating prompt's transient retry status may instead name
that validated provider namespace and its exact `tau provider login` command.
It never includes Secret paths, error prose, credential identities, or content;
the watcher-visible retry category remains unchanged.

Profile files, OAuth tokens, and API keys are local secrets. They must not enter
model-visible output, notices, traces, debug logs, or fixtures. Debug captures
may contain full prompt and tool-result content and therefore remain gated by
explicit durable-session policy. New captures are zstd-compressed on one
bounded best-effort background writer; overload, write failure, or process
shutdown can omit captures but never delay provider or UI work. Detailed
credential and response controls are owned by [`SECURITY.md`](../SECURITY.md).

Provider settings never contain OAuth or API-key values. Authenticated profiles
reference typed version-zero credentials in their configured-instance Secret
scope. Supported local-compatible profiles may instead explicitly select
`credential: {"kind":"none"}`; they perform no Secret lookup. Missing
credential selection remains invalid, so credential loss cannot silently become
an unauthenticated request. The extension uses compare-and-swap for rotating
OAuth refresh tokens. Credential rotation is visible without restart; settings
changes require restart. See
[SPEC-extension-secret-storage](../../../specs/SPEC-extension-secret-storage.md).

## Runtime and worker flow

Protocol startup publishes provider kind and subscriptions, hydrates configured
profiles from Secret storage, declares only routes with locally usable
credential material, and then signals readiness. Missing or malformed
credentials omit their routes. Subsequent prompt, prewarm, and quota work
rehydrates credentials; an observed credential-generation or usability change
publishes a complete replacement declaration. Local usability means Tau can
parse the configured credential and construct the route, not that the remote
service will authenticate it. The harness derives canonical model state after
activation. The normal `tau-client` writer is the only protocol serialization
path.

Prompt workers prepare one typed `PeerOutput`, measuring its exact protocol size
against the 16-MiB decoder boundary, then enqueue that owned value before waking
the manual main loop with `ManualRuntimeWaker`. The main loop performs
cancellation arbitration before passing the same measurement to
`ClientHandle` for the stricter 8-MiB admission and synchronous writer flush.
Only the client writer serializes the accepted value to transport. Wakes are
coalesced, so the loop drains both harness input and worker messages before
blocking again. Prewarm work is
supervised separately from prompt concurrency. A finite retryable outcome emits
`ProviderAttemptFailedReported` and releases the full prompt and worker permit.
The harness owns delayed retries, cooldowns, manual claims, and fresh successor
materialization under
[SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md).
The builtin advertises admission capability and executes only a matching
single-use Execute grant, not the ordinary prompt-created observer event.

Disabled-by-default private TRACE observation carries one content-free local
measurement from the real input decode through handler materialization, selected
settings clone, Secret/OAuth/quota admission and content-free worker-slot queues,
and thread start. It correlates by ownership of the prompt's existing APID value
without rendering that value. The fixed scalar schema contains only durations,
encoded byte counts, bounded counts/depths, and closed class labels; it creates
no protocol acknowledgement, event, journal, capture, durable fact, or scheduling
authority.
The disabled specialization performs no observation-specific clocks,
allocations, byte sizing, hashing, I/O, trace construction/emission, dynamic
stage traversal, or retained observation state. Ordinary provider work and its
fixed inert `Option::None` carrier checks/moves remain intentionally unchanged;
full type-level specialization of provider policy state is outside this local
diagnostic boundary.
The deliberately unstable reader seam is documented by
[ARCH-tau-client](../../tau-client/specs/ARCH-tau-client.md).

The main loop queues content-free initial and successor preparations for
credential admission. It correlates bounded Secret reads and compare-and-swap
results, coalesces OAuth refresh by Secret path, credential-content
generation and provider (OAuth client ID instead of provider name for Grok),
and reports Prepared in the order it accepted the preparations. Under one immutable startup policy, Standard and Lite
requests can use the same rotating token. They share an OAuth refresh in flight
and any permanent refresh rejection, but inference retry identity still
includes the mode. Prepared identifies the current opaque profile epoch without
holding a worker slot; Ready reserves one slot until Execute or Release.
Private episode anchors preserve retry identity across automatic retries. Once
the harness accepts a manual retry claim, the retry goes through the same fresh
credential boundary.
The queue retains no full prompt while preparations wait for admission. Each
Secret operation has a finite response deadline. When that deadline expires or
cancellation or shutdown occurs, the main loop removes the operation's
correlation authority, so a late result cannot dispatch work or change runtime
state. Credential I/O and OAuth network work therefore leave the loop free to
handle cancellation, shutdown, worker reconciliation, and unrelated
preparations. Best-effort initial quota work advances after `Ready` in
incremental reactive rounds and never gates inference.

Prompt cancellation is cooperative. Queued preparations can be removed immediately,
the harness can retire delayed retry debt, and backends may register prompt-specific transport
wakers. Input EOF stops new work while allowing active workers to flush; explicit
disconnect or shutdown cancels pending work and wakes registered transports.
After terminal disconnect, detached workers retain finite network bounds but no
longer reconcile into the dropped runtime loop.

Harness-scheduled cache refreshes remain subordinate to real prompts and the
harness's shared provider cooldown. Shared prewarm/refresh lowering preserves the
prefix's provider-hosted tools exactly, alongside ordinary tools. The Provider correlates each bounded request and
cancellation, enforces a receipt-relative fail-safe deadline, and emits exactly
one content-free terminal report for admitted work. The harness suppresses cooled
candidates before dispatch and cancels matching active refreshes without
reclaiming slots early. Existing supervisor exact-key
deduplication, global capacity, profile rotation, cancellation, and shutdown
bounds remain defense in depth below the harness scheduler, which alone owns
one-per-Provider admission. See
[SPEC-provider-cache-refresh-lifecycle](../../../specs/SPEC-provider-cache-refresh-lifecycle.md).

Adapters classify typed terminal provider failures independently of display
text. Terminal failures bypass retries, and raw provider bodies never become
closed failure categories. Watcher projection of bounded provider work is
governed by [SPEC-agent-watch](../../../specs/SPEC-agent-watch.md).

Public Responses WebSocket terminal code, type, or incomplete-reason detail is
bounded to 128 Unicode scalars and may enter the final failure diagnostic after
visible escaping of controls and terminal-unsafe Unicode. Ordinary printable
detail remains intact: Tau deliberately applies no pattern-based secret
scrubbing. An operator-configured provider can therefore theoretically reflect
sensitive content in that bounded diagnostic. The visible display projection
does not affect the closed failure category, recovery, or retry decision:
classifiers retain the original bounded detail.
