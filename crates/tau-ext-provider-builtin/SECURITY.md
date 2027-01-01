# tau-ext-provider-builtin security boundaries

## Referenced image inputs

The provider receives typed image descriptors over configured local-extension
IPC and fetches them only through the existing known-key Blob API. Its
process-local cache holds private digest-verified encoded bytes, never tokens or
decoded rasters. Each use independently validates exact size, MIME and decoded
dimensions before model submission; a cache hit does not establish durable-store
health. Failure reports contain fixed text, never keys, image bytes or storage
paths. Opaque provider JSON is not searched for references.

Cache residency, active transfers, RPC correlation and consuming-request
materialization have independent finite bounds described in
[ARCH-tau-ext-provider-builtin](specs/ARCH-tau-ext-provider-builtin.md).
Internal waits use completion/cancellation notifications and real deadlines;
only external Blob Busy uses bounded backoff because that API provides no
capacity notification. Canceled Open replies retain best-effort Close authority
even after a successful channel send; the server's fixed read expiry covers
lost responses or failed cleanup. Shutdown revokes worker endpoints and evicts
cache residency. Preserve these cancellation, metadata-validation, privacy and
late-allocation oracles when changing the resolver.

## Declaration inspection

The opt-in inspection branch parses only supplied credential-free profiles and
returns unverified candidate model metadata before network/runtime construction.
It does not acquire an extension-data client, read credentials, resolve named key
sources, initialize quota or invoke providers. Invalid profiles produce a closed
gap without raw profile diagnostics. The CLI supplies only config-owned profiles
and explicitly reports state-owned profiles omitted. Ordinary model publication
still requires the existing runtime credential acceptance; inspection is not
publication or availability evidence.

## Private receipt diagnostics

The dedicated disabled-by-default `provider-builtin.receipt` TRACE target measures provider input receipt through
prompt-worker start. They carry only fixed-cardinality scalar durations, encoded
frame and Secret-value byte counts, profile/RPC/queue counts, and closed class
labels. APID correlation remains in process-owned Rust values: receipt-observation
events never contain prompt, model, profile, Secret, path, account, cursor, error,
credential, or protocol identity values. The diagnostics create no event, journal, capture,
wire field, acknowledgement, or policy authority. Exact sizes and timings can
still reveal workload metadata, so operators must treat enabled traces as
private.
With this target disabled, the plain reader and provider loop perform no
observation-specific clock, allocation, byte sizing, hashing, I/O, trace
construction/emission, dynamic stage traversal, or retained observation state.
Fixed inert `Option::None` checks/moves inside ordinary provider ownership are
not diagnostic authority or work.

## Private output-cost diagnostics

The disabled-by-default `provider-builtin.output-cost` TRACE target observes
only sampler materialization item counts/bytes and durations plus typed worker
report measurement, queue depth/age, and drain batch size. Its correlation is a
process-local monotonic scalar and never contains APID, model, profile, account,
endpoint, response, error, protocol field, or content. Observation state remains
bounded to one optional scalar record per in-flight typed output and never
enters an event, journal, capture, wire field, debug JSON, or protocol message.
Enabled TRACE follows the ordinary extension stderr logging path and can
therefore enter the owner-private per-session component log and optional
operational mirror with surrounding extension/session/process attribution.
Exact sizes, timings, queue shape, and ordinal correlation remain private
workload metadata and can be heuristically correlated with nearby log records.
Disabled operation performs no observation clock, allocation, dynamic traversal,
depth mutation, or trace construction.

## Quota lifecycle

ChatGPT quota credentials remain in this in-process extension and never enter
protocol events, logs, or transcripts. The single runtime loop owns profile
epochs, sequences, bounded merge state, fetch coalescing, and refresh/reset
scheduling. Worker results carry their captured epoch/profile identity and are
discarded after rotation. Every prompt and retry-time credential reload
reconciles the profile before rolling observations can commit. Quota I/O is
best-effort and independent from prompt concurrency and retry budget.

The harness owns shared inference cooldown recovery. Only a
cancellation-validated successful terminal from the exact finite attempt that
probed the current generation may clear a cooldown; quota telemetry has no recovery
authority. Release preserves independent prompt deadlines and unrelated
providers, connection incarnations or generations. Configured
credential, endpoint, or backend-family identity rotation invalidates only the
old provider profile cooldown. The provider reports an opaque process-local
profile epoch, never a credential-derived identifier; private credential pins
remain inside this extension.
Ordinary inference retains unbounded transient retry authority. Standalone
compaction uses the same harness-owned classified jittered Fibonacci scheduler.
Only pre-output transport failures retain logical work across five-attempt
bursts with longer, capped backoffs; other classes terminalize at or beyond five total attempts.
Deterministic and post-semantic-output failures gain no retry authority.
The harness durably records known failed-attempt boundaries and exact ordinary
successor obligations. It does not persist a delayed provider prompt,
credentials, profile epochs or shared cooldowns. Standalone restart still needs
explicit recovery and does not reclassify historical failures.
The terminal transient failure still extends matching shared cooldown state,
preserving availability evidence that paces other same-profile work.

Parsed usage-window reset hints remain informational and are not scheduler lower
bounds. The harness probes through the existing per-episode jittered Fibonacci
cadence (10-second production base and 30-minute generated ceiling) and
same-profile cooldown because access can recover before a reported reset. Shared
cooldowns, up to five seconds of stable prompt-local boundary jitter, and bounded
prompt-worker concurrency limit synchronized load; they do not guarantee one
probe per profile interval when multiple prompt-local retry states are parked.
Revisit this policy if provider load guidance, the concurrency override, jitter,
or shared-cooldown semantics change.

The extension owns serialized Chat Completions/OpenRouter profiles, model
publication, public response sampling, and finite-attempt reports.
Both wire backends receive only finite-attempt inputs and return typed outcomes;
they cannot write protocol frames. Codex resolved credentials/configuration are
opaque non-`Debug` values, and backend dispatch/byte/semantic-progress facts
contain no bearer, account, prompt, or provider-body data.

Content-free preparation refreshes mutable credentials before the extension grants
a bounded worker slot. `Execute` consumes that exact grant once and is the only routed authority
to receive a materialized prompt. Release and cancellation retire unused
reservations; the ordinary prompt-created observer event cannot dispatch a
second worker. Retryable reports relinquish the full prompt and execution slot.
Only private episode credential anchors survive while the harness waits.
Native transport and credential repairs inside one attempt remain bounded
backend work, not independent logical retry authority.

Public Responses attempts bound request/connect/header work and then separately
bound each SSE/WebSocket stream's semantic-idle and absolute lifetimes.
Qualifying semantic output renews only the former; transport keepalives and
control traffic cannot prolong a stalled attempt. Cancellation remains
cooperative during these waits. Revisit this boundary when changing public
Responses timeout, framing, semantic-progress, or cancellation behavior.

Codex OAuth response parsing, byte caps, and credential-safe error formatting
are governed by [`tau-provider-codex/SECURITY.md`](../tau-provider-codex/SECURITY.md). This
extension logs only the typed error's default safe projection and never its
untrusted parsed provider fields.

Permanent refresh suppression is memory-only and keyed by the credential record
generation. Its types have no credential-revealing debug projection. Secret-scope
compare-and-swap serializes refresh publication, and a losing refresher reloads
the winning generation rather than retrying a rotated refresh token. Closed
credential-invalidating 400/401 codes may suppress the exact generation for this
process. Rotation clears it; restart may retry once.
Separately, one canonical inference HTTP 401 authorizes at most one forced
reload/refresh for the exact resolved credential generation, even while its
local expiry remains current. Failure or a refresh that retains the rejected
access token blocks automatic replay for that generation. Refresh publication
and losing-CAS adoption require the same non-empty ChatGPT account identity;
missing, internally inconsistent, or changed identity fails closed before the
prompt can continue. The current credential contract does not retain an ID
token, so user-id and workspace-class claims cannot be pinned reliably when the
refresh response omits that optional token.
The bounded rejected-generation history survives temporary profile removal or
backend-family replacement within the process, preventing remove/re-add from
re-authorizing the same bearer.

The cross-component authority and no-guessed-applicability rule are defined by
[GATE-provider-quota-pacing](../../specs/GATE-provider-quota-pacing.md).

## Runtime cache contract

Generic model `cache_contract` values are operator assertions for one exact
configured route. The extension does not infer TTL, renewal, quota, privacy, or
deletion semantics from endpoint, model/provider name, request controls, cache
usage, OpenRouter routing, or recent hits. Provider-independent contradictions
fail profile parsing, and current production profiles cannot claim a typed
manual-delete operation because no existing backend owns one.

Published contracts contain only closed capability/privacy categories,
durations, quota classes, and adapter-owned prefix version `1`. They contain no
prompt content, cache key, cache/object identifier, region, timestamp, hit
history, or lifecycle state. They use the existing transient provider-model
declaration and current-state path and add no refresh/delete traffic, semantic
journal data, cold replay, or restart reconstruction. Unknown ZDR, residency,
quota, output, price, or TTL facts remain unknown and cannot authorize automated
renewal. A recent hit never becomes hard-TTL evidence.

Generic Chat Completions `extra_body` can carry an opaque reference to a named
object managed outside Tau. Tau preserves the configured request member and
clones it into attempts, but it does not validate its privacy or residency,
model it as cache-object state, or perform create, recovery, PATCH, delete, or
external-storage accounting. The operator owns retention, deletion, residency,
zero-data-retention suitability, and billing for such an object. Native parsing,
lifecycle, or accounting would cross this boundary and requires review before
implementation.

## Scoped credential records

Authenticated settings contain one opaque `credential.identity` and a closed
credential-slot kind. The identity can resolve only to that slot under the
selected extension's Secret scope; it survives a provider-profile filename
rename without making settings point at arbitrary filesystem paths.
Supported local-compatible profiles may instead use the exact explicit
`credential: {"kind":"none"}` marker, which neither creates nor reads a Secret
record. Missing or malformed credential selection remains invalid. For stored
credentials, the runtime reads a typed version-zero OAuth or API-key record
through Secret RPC before publishing that provider's models and again at every
prompt boundary. Unavailable, malformed, wrong-kind, or wrong-version records
exclude the provider. Diagnostics may identify provider names and safe error
categories but never secret paths, values, or host filesystem paths.

Initial Configure validates every filename and full provider profile before
retaining one parsed immutable snapshot or publishing models. One invalid entry
rejects the complete snapshot through exactly one bounded `ConfigError`; the
extension publishes neither models nor `Ready`. Invalid-filename diagnostics
expose no raw filename. Profile-validation diagnostics may identify only the
already-validated provider name and a closed reason. Neither form exposes paths,
raw settings, or values. Prompt-time loading clones the already-validated
snapshot before credential hydration, so it cannot reparse or log malformed
persisted settings. Preserve that invariant if runtime reconfiguration or
snapshot mutation is introduced.

Named API-key sources are setup/login/startup authorities, not runtime credential
inputs. Setup and login resolve the exact configured declaration only while
holding the providers instance lock, then take the Secret lock and publish the
bounded typed record. Setup activates settings last; login instead revalidates
the existing profile's exact source and bytes and changes only its Secret. Login
never writes a profile, follows and preserves supported config leaf symlinks, and
cannot create a shadow state profile. Resolution, validation, or size failure
before atomic replacement leaves the previous credential unchanged.
A post-replacement permission, directory-sync, or lock-release failure may report
failure after the new credential became visible. Harness startup uses the same lock order
and one shared closed reference parser, publishes empty typed records for
unavailable bindings, and retains that locked settings generation for
Configure. Bound declaration values never enter Configure, logs, notices, or
provider settings; warnings expose only configured instance, provider, and
source names.

Changes to login profile identity checks, lock ordering, named-source resolution,
Secret size enforcement, config-symlink handling, or settings mutation require
focused credential-persistence and symlink review.

## Provider cancellation boundary

Broadcast cancellation uses two synchronized generations. The provider runtime
generation rejects or replaces late worker output and retry outcomes, while the
shared cancellation generation aborts active backend and retry checks. Abort
wakers are snapshotted under the cancellation mutex and invoked after unlocking.
Registration compares its captured generation under the same mutex, ensuring
that it is either included in a later broadcast snapshot or immediately observes
an already-completed broadcast without a lost wakeup. Cancellation remains
cooperative for transports that do not register an abort waker.

Fresh ChatGPT WebSocket upgrades use this same linearized abort registry and a
separate bounded provider connection deadline. Their transient connecting event
contains only fixed status text: endpoints, account identifiers, credentials, and
raw transport diagnostics remain inside the provider process.

ChatGPT prewarm uses a separate main-loop-owned supervisor. Duplicate work is
suppressed per provider/target-agent cache owner and total concurrent work is
capped at the default WebSocket pool capacity; real prompts, cancel,
shutdown/disconnect, and profile rotation wake and cancel the worker. The
transport bounds upgrade and response time, and pool invalidation prevents
stale reserved sockets from returning after profile/session boundaries.
Terminal harness disconnect drops loop-side completion tracking only after
cancellation; detached work retains its abort source and finite bounds.
Prewarm cancellation callbacks run under their private registry lock and may
only wake the worker or transport. Guard unregistration joins an already-started
callback; callback code must never re-enter that registry. The pool checks the
atomic cancellation flag and reservation validity under its own lock at socket
publication.
Provider execution output crosses the trusted local extension boundary as explicit
transient `_reported` events. The harness, not this extension, publishes correlated
canonical provider facts and directed retry outcomes. Terminal report image bytes are
cleared from generic live/debug projections; canonical provider transcript handling
retains its existing policy. See
[SPEC-provider-execution-reports-and-canonical-facts](../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).

## Tau-owned summary compaction fallback

Chat Completions, OpenRouter, and public Responses models advertise a generic
standalone summary fallback with no proactive threshold and
independent token-output/narrative-byte limits. An explicit
`local_summary_compaction` profile may override those native-domain limits. Tau
sends the ordinary provider request prefix for the
immutable cut, including the normal system prompt, tools, history, images, raw
tool arguments, and cache controls, then appends one harness-authored
`<summary_request>` message in the `System` role. Any tool call fails without
execution. Tau accepts one nonempty bounded assembled assistant narrative and
excludes reasoning and opaque replay data from the summary. Tau stores the raw
summary text once as a `ToolData` checkpoint and adds the `compaction_recap`
frame only when sending the recap to the model. Ordinary opted-in debug capture
applies.
For Chat Completions, validated output-limit terminals instead retain bounded
provisional narrative and full reasoning in durable standalone failure facts.
Successors replay separate response groups with harness-framed steers; configured
narrative and reasoning byte bounds apply separately across the retained chain.
Only successful assembled narrative replaces context. Canonical no-output
continuation capacity rejection discards active provisional material and retreats
to the immediate smaller closed original prefix; cancellation and other terminal
failure also end active replay. None of these outcomes erase earlier immutable
failure facts. Those journals, traces, and exports can contain sensitive model
reasoning and narrative even when debug capture is disabled, and require the same
private handling as other stored provider output.
Unsupported output, insufficient context, cancellation, route loss, stale state,
and post-output failures end the durable transaction without inference fallback
or ambiguous resend.

Provider settings contain no credentials. The extension reads typed version-zero
OAuth and API-key records only through its configured-instance Secret RPC,
reloads them at prompt time, and persists OAuth rotation with generation
compare-and-swap. Secret frames and decoded records must never enter logs,
events, transcripts, errors, or debug output. This boundary is specified by
[`SPEC-extension-secret-storage`](../../specs/SPEC-extension-secret-storage.md).
Lifecycle-aware cache refresh requests arrive only through trusted configured
extension IPC and can contain the complete previously sent prompt prefix. The
built-in Provider does not log or rebroadcast that payload. It correlates
cancellation by validated refresh id, applies a receipt-relative fail-safe
deadline, and reports only a closed content-free status. The prompt prefix
crosses trusted directed IPC and backend execution, but the Codex warm path
retains no exact request or response capture. Its private scalar operation
records omit that content and describe backend execution only, not authenticated
refresh-terminal acceptance.

Image generation, enabled by default unless its ChatGPT profile opts out, uses
only the selected profile's credentials.
With ordered edit attachments, Tau sends the named original blob bytes,
including embedded metadata, to that same remote account. Hash possession
does not establish provenance or permission to disclose. Known-key downloads
verify exact size/digest and acknowledged Close before dispatch; the worker
fully decodes supported static media before paid work. Tau does not use previews,
scan history, fetch external URLs or upload files to OpenAI. Missing, expired,
corrupt, animated or over-budget inputs fail without generation fallback.
Canceled Open and Begin requests retain bounded authority to Close or Abort
late allocations. Canceled workers retain admission slots until completion.
An authenticated Available blob reply must precede the paid effect. The
fixed subscription endpoint and `gpt-image-2` model never fall back to another
account, an API key, or another generation attempt. Quota, authentication,
transport and storage failures terminate the call. A valid, matching Blob
`Busy` reply means storage refused that RPC. Tau can retry just that RPC
within the original call's bounded retry budget, reusing any bytes it already
has. Tau never repeats the Images request or retries an ambiguous storage
outcome. Tau bounds response bytes and PNG decoding; output original bytes
cross only the backend response and typed blob
upload, not ordinary tool-result payloads, transcripts, or diagnostic logs.
The result contains only a hash key, size and MIME type. Shared originals retain
the blob store's session-independent lifetime, including ephemeral sessions.
Cancellation and timeout stop local waiting without proving remote work stopped;
a race with blob finalization may leave an unreferenced original. This is a
reliability boundary under trusted configured-extension IPC, not hostile local
process isolation.
