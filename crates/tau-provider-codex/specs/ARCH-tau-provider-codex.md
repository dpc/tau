# ARCH-tau-provider-codex: tau-provider-codex architecture

## Partial answers and explicit response continuation

Assistant `partial_answer` is stable answer text, not commentary or a final-answer
summary. Its typed phase survives streaming, durable history, and raw or typed
request replay. The phase neither completes a turn nor requests more sampling.
Tau preserves observed phases across target models. It replays unrecognized phase
strings as opaque provider syntax and leaves absent phases absent.

For ordinary inference, the harness treats completed/done response envelopes with
boolean `response.end_turn=false` as requests for another sampling through its
ordinary committed activation and dispatch-checkpoint path. Missing, malformed,
or true values retain output-derived completion. Actual tool calls take precedence and
use their ordinary closed tool round; standalone compaction gains no continuation
authority from this flag. The harness commits and accounts for each completed
response once. The adapter does not loop sampling or synthesize user or tool input.

The harness permits at most 16 additional no-tool samplings per outer turn.
The next nonterminal response settles with a visible limit error, preserving
accepted output and usage. The count derives from selected durable response and
outer-turn records, so restart and compaction do not reset it. An unclaimed
committed response may resume after restart; a committed successor checkpoint
uses existing uncertain-dispatch recovery rather than repeating paid work.
Cancellation and final outer-turn completion retire continuation authority.

Provider output is constrained by
[SPEC-provider-response-streaming](../../../specs/SPEC-provider-response-streaming.md).
Curated provider wire evidence follows
[SPEC-tau-provider-codex-curated-vcr](SPEC-tau-provider-codex-curated-vcr.md).

## Failed response accounting

The adapter preserves response-local IDs and available usage from Codex
`response.incomplete` and `response.failed` envelopes for each finite outcome.
Retryable outcomes carry that evidence to `ProviderAttemptFailedReported`;
terminal outcomes use the finished report. Known zero remains distinct from
absent usage, including cache reads/writes, and measured WebSocket pool deltas
remain associated with the attempt that observed them.

The harness owns durable failed-attempt accounting and logical retry budgets.
Ordinary failure facts and standalone execution accounting have distinct ledger
owners, so standalone failure evidence is not counted twice. Successors never
inherit earlier usage or IDs, and missing evidence stays unknown. Failure output
is discarded; neither `end_turn=false` nor an accounting ID grants successful
continuation or response-chain authority. Retry classification and bounded
transport repair are unchanged. See
[SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md).

## Account quota telemetry

This adapter owns the isolated ChatGPT `/wham/usage` full-snapshot and WebSocket
`codex.rate_limits` sparse-observation contracts. It normalizes only bounded pool/window
facts and preserves independent usage and timing observations; credentials,
account ids, credits, and provider prose never leave the in-process provider
boundary. Applicability and UI pacing are owned above this crate as specified
by [SPEC-provider-quota-pacing](../../../specs/SPEC-provider-quota-pacing.md).
The official WebSocket contract assigns a valid nameless `codex.rate_limits`
turn event to the canonical default `codex` pool. Explicit valid
`metered_limit_name` or legacy `limit_name` values take precedence, while a
JSON null is treated as absence. Every present non-null pool field must
normalize successfully, including a lower-precedence legacy field, or the
observation is rejected rather than falling back.

## Typed audio tool output

Only `gpt-6.3-astra` advertises `tools:audio-results`. Following the
[Codex protocol](https://github.com/openai/codex/blob/cb44e038f36b16ccc2141c81b10e7dd42917e0da/codex-rs/protocol/src/models.rs),
Tau puts `input_audio` after the text in native function, custom, and background
tool outputs. The `input_audio` item carries an `audio_url` data URL for WAV,
MP3, M4A, WebM, or Ogg. Audio and images share the inline media request budgets
and follow the same data URL redaction rules.

## Typed image tool output

Image generation is a separate finite backend operation, not Responses
inference or typed image input. `image_generation` uses the selected subscription
credentials for one fixed `gpt-image-2` request to `/codex/images/generations`,
or the sibling `/codex/images/edits` endpoint for a nonempty, ordered list of
validated originals.
Edits use bounded inline data URLs in JSON, never remote URLs or file uploads.
Static PNG/JPEG/WebP validation preserves original bytes and metadata, with
independent count, raw-byte, encoded-body and sequential decode budgets.
The edit shape follows the official Codex client at revision
`695961ee88a2c84c0919814a4345b94a2d10f3ca`; this does not establish live entitlement.
Both operations disable redirects and transport retries. The adapter bounds the
response, validates one complete PNG, and returns its original bytes unchanged. No provider prose,
image bytes, or base64 enters diagnostic output; callers own blob storage
and ordinary tool lifecycle. Both Standard and Lite profiles may opt in, without
claiming account entitlement or probing it.

Tau advertises image input and image tool-result support for these audited
ChatGPT/Codex models: GPT-6 Sol, Sol 6.1, Terra 6.1, Luna, and Astra; GPT-5.6
Sol, Terra, and Luna; and GPT-5.3 Codex. Tau no longer advertises retired GPT-5.5,
GPT-5.4, and GPT-5.4 Mini. Explicitly configured historical IDs retain their
audited image support without claiming current account entitlement.
Tau uses the same exact-model predicate to publish support and lower results to
the wire. Adding a model to the catalog does not grant image disclosure. Tau
lowers successful typed results to `function_call_output` or
`custom_tool_call_output`, matching the call type. The `output` array lists
normalized `input_text` followed by `input_image` data URLs. Tau retains the
canonical binary bytes and encodes them as base64 only in the outgoing request.
For Responses Lite, Tau prepares high-detail images locally and omits `detail`.
On models or routes without image tool-result support, Tau sends a bounded omission marker in place of
image bytes.

Attributed background output uses the same array on the unpaired
`agent.tool_data` carrier. The timed envelope precedes the images; no
`call_id` is added. Both carriers share the request budget.

The October 5, 2026 source audit uses OpenAI Codex revision
[`7f892275`](https://github.com/openai/codex/tree/7f892275e31002f0422477c6219189284560e689):
its [model metadata](https://github.com/openai/codex/blob/7f892275e31002f0422477c6219189284560e689/codex-rs/models-manager/models.json)
declares text/image input for the GPT-6, GPT-5.6, and GPT-5.5 entries above.
OpenAI's model docs declare text/image input for
[GPT-5.4](https://developers.openai.com/api/docs/models/gpt-5.4),
[GPT-5.4 Mini](https://developers.openai.com/api/docs/models/gpt-5.4-mini), and
[GPT-5.3 Codex](https://developers.openai.com/api/docs/models/gpt-5.3-codex).
The upstream [image tool](https://github.com/openai/codex/blob/7f892275e31002f0422477c6219189284560e689/codex-rs/core/src/tools/handlers/view_image.rs)
checks model image-input metadata and emits native `function_call_output` image
content, with no GPT-5.6-only wire restriction. This is source/metadata evidence,
not a live account-entitlement or visual-fidelity test. Unknown/experimental
model IDs remain text-only; Lite and compaction support remain separate.
GPT-6.2 Astra and Sol use the same image contract. Their exact
[Astra](https://developers.openai.com/api/docs/models/gpt-6.2-astra) and
[Sol](https://developers.openai.com/api/docs/models/gpt-6.2-sol) model pages
establish image input; the generic modality-gated `view_image` handler at
[Codex revision c08843a5bd](https://github.com/openai/codex/blob/c08843a5bd16de5524129b2f4270490447991984/codex-rs/core/src/tools/handlers/view_image.rs)
establishes native image function output. That checkout has no exact GPT-6.2 catalog rows, so this evidence does not
establish private Lite or native compaction support. The later catalog evidence
under [Responses modes](#responses-modes) governs Lite. These models use
local-summary compaction.

For GPT-6.3 Astra, its exact row in the [Codex 0.177.2 catalog](https://github.com/openai/codex/blob/50f488a05be806686c5a512dd32044d8ded0b3ac/codex-rs/models-manager/models.json)
establishes text and image input, and [its image tool handler](https://github.com/openai/codex/blob/50f488a05be806686c5a512dd32044d8ded0b3ac/codex-rs/core/src/tools/handlers/view_image.rs)
establishes native, typed image function output. Tau keeps local-summary
compaction and sets Astra’s context budget to the pinned Codex catalog’s
configurable maximum of 872,000 tokens. The upstream Codex client defaults to
272,000 tokens; the public API limit does not set Tau’s budget. The source comparison leaves
Standard tool rounds on individual subscription accounts unverified.

The Terra 6.1 audit uses the same modality and native function-output evidence from
[Codex revision 19d730175](https://github.com/openai/codex/tree/19d730175f68d56aba23eae6c765b4e133299069)
(October 27, 2026). Tau does not advertise native compaction, phase, or
`ultra` delegation for Terra.

Normal inference, WebSocket, replay, and standalone compaction share this item
converter. When lowering a request, Tau caps images and audio together at
24 MiB of canonical inline media bytes and 32 MiB of media-attributable data
URLs. Tau replaces data URLs with metadata before saving debug request files
and VCR matching fixtures.

## Transport

Ordinary ChatGPT/Codex Responses inference always uses the pooled WebSocket
transport. There is no surface or transport selector and no HTTP/SSE inference
fallback. Capability, connection-limit, and retryable WebSocket failures surface
to the harness's logical retry scheduler rather than replaying the prompt over HTTP.
HTTPS remains supported for OAuth and quota acquisition. Native standalone
ChatGPT compaction uses the ordinary pooled Responses WebSocket route
and ends the selected window with one
`compaction_trigger`. Per-request metadata identifies Tau truthfully and carries
the model/service-tier routing hint; Tau does not claim a Codex installation or
attestation identity.

The final WebSocket serializer admits at most 16,000,000 UTF-8 JSON bytes
(decimal 16 MB), including controls, tools and encoded media. Equality fits.
It checks only the actual selected delta, full replay, native compact or local
summary envelope before publishing dispatch and enqueueing the request. A fitting delta
does not exempt a later full fallback. This conservative local limit is not a
token limit or a claim about every server. A rejection preserves prior dispatch and
accounting evidence if this logical attempt already reached the backend.

If the selected frame exceeds this limit, Tau replaces **all** typed inline
media in that frame with omission markers before the final size check. This
includes images and audio the model has not seen yet and applies to prewarm
frames too. Tau leaves opaque items and canonical history intact. An exact live
anchor reuses the prefix as sent. Full replay can change that projection and
lose cache reuse from the first changed item.

Typed local size rejection and peer 1009 can authorize harness-owned smaller
prefixes only without semantic progress; neither authorizes retrying identical
work. Accepted compaction results report a before/after ordinary-input-array byte
comparison, excluding the trigger and fixed controls. Local narratives use the
same synthetic user replacement as the harness. The harness persists this
comparison and stops automatic recurrence only on strict growth plus renewed
compaction need.

Every published Codex model supports the common standalone operation. Native
capability selects implementation, not configured policy eligibility. Known
native absence selects Tau's local-summary lowerer; definitive native absence
before semantic output permits one local request in the same transaction.
Local summary replaces the exact trailing trigger with the shared summary
instruction and uses ordinary lowering with tool choice disabled.
It keeps semantic output private, rejects recognized tool/forbidden output, discards
reasoning, and accepts one bounded narrative. The private Codex wire has no
supported output-token cap; acceptance byte bounds do not cap remote generation.
Existing WebSocket receive/retained-state bounds and cancellation still apply.
Local summary never repairs transparently. Pre-output transient failures use
the same harness-owned bounded logical retry policy as native compaction;
cancellation and post-content native failures never fall back.
A clean completed local response with only bounded reasoning or empty narrative
reports typed unusable-summary failure to the harness. It does not retry within
the adapter; the harness owns bounded smaller-prefix successors. Native opaque
output and partial-stream errors never gain that authority.
Unknown events, item/part kinds, and extra fields are ignored with bounded,
sanitized compatibility logs. Standalone summaries skip unknown item projection;
ordinary inference retains its existing opaque unknown-item replay fidelity.
Native compaction selects exactly one recognized compaction item at its original
wire index, so ignored items may precede it. Known identity/lifecycle constraints
and required completion remain unchanged in both live parsing and raw replay.

For either implementation, Tau may send only the unsent suffix of the exact
normalized provider-closed target on a matching live ordinary chain. The
model, mode, system prompt, canonical prefix, tools, controls and
`prompt_cache_key` must match, except for per-turn tool choice. Otherwise Tau
replays the full target. Neither prewarm nor standalone results can anchor a
compact request. Tau never claims a retreated prefix through
`previous_response_id`; compatible provider prefix caching may still hit.
Fixed system/tool material and provider-specific wire expansion are not
compared with model token-window metadata. Canonical upstream context rejection
owns token-capacity admission and authorizes strict-predecessor retreat.

Native compact completion preserves provider usage, including cached-read and
cache-write counters, in the ordinary `ProviderResponseFinished.usage` path.
Each durable pass is accounted independently.
Transient native compact failures retain transparent repair and logical retry
only while the attempt has accepted no semantic compact output. Once the parser
accepts a compact item, any later failure discards the tentative item and
terminalizes that logical request without another paid dispatch. An error event
is processed before any item-shaped fields in that event, so such an error is
non-progress and remains retry-eligible. Final failures, including pre-output
transient exhaustion and failures after accepted semantic output, pause ordinary
inference on the matching model and lineage and require explicit recovery.
Fresh ordinary terminals and restart do not lift that pause. Historical
fresh-terminal successors remain replay-valid, but the scheduler creates none.
Ordinary inference retry policy is unchanged.
This boundary implements
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md).
The writer sends a 25-second `websocket_control_ping` WebSocket control frame
only to keep an idle transport path alive. It is not a Responses envelope, never
starts inference, and cannot refresh a prompt cache.

Tau caps each incoming WebSocket frame and complete text message at 1 MiB. The
async reader forwards bounded raw text through one queued provider-event slot,
so a faster upstream is backpressured without dropping or reordering events.
The synchronous turn owner parses each event once and lexically indexes the
same bounded raw bytes for exact replay sidecars without a second JSON
interpretation. Only during eligible ordinary inference may the raw reader offer
bounded `responsesapi.websocket_timing` candidates it has already read to a lossy
private diagnostic worker before sending the text unchanged. Only the worker
decodes these candidates for diagnostics. It can submit provider-reported scalars
only after matching the accepted terminal response ID for that socket dispatch.
The worker does not drain the lane or extend the lifetime of the socket or
request. See [Codex provider-reported timing](../../../docs/providers.md#codex-provider-reported-timing).
One finite attempt admits at
most 64 MiB of cumulative received text, including a discarded transparent
repair dispatch, and separately admits at most 64 MiB of logical retained
semantic state. The retained-state model charges output slots and retained
assistant, reasoning, tool, terminal-event, and opaque replay data before mutating the live
state; it is not an allocator-RSS estimate or an output-item count. Equality at
either budget is accepted. The first excess retires the socket and returns one
fixed content-free terminal invalid-response error without spending repair or
logical retry budget.

The extension supplies opaque resolved credentials and startup-stable mode/model
configuration to one `CodexRuntime`. Public backend outcomes are finite and
typed: dispatch timing, cumulative transport bytes, semantic progress, success,
cancellation, repetition, retryable failure, or terminal failure. The backend
does not expose its request, pool, quota parser, or mutable stream internals and
does not write harness events or sleep for logical retry.

An independent private backend-stage TRACE target can observe a finite
inference or standalone-compaction attempt over WebSocket or unary HTTP using
only closed backend/transport/outcome classes and scalar durations, sizes,
counts, and presence flags. The trace
shares the existing dispatch and typed semantic-qualification boundaries and
never carries prompt, model, endpoint, account, credential, error, or response
values. Disabled selection constructs no observation state and has no effect on
pooling, retry, cancellation, replay, or public updates.

Envelope diagnostics carry complete-text-message read timestamps through the
existing bounded inbound channel and summarize received Ping/Pong counts and
last-seen times in constant-size, content-free state. These transport controls
never grant application or semantic progress. Ordinary inference's profile-selected
application-message idle deadline defaults to 300 seconds; prewarm and standalone
compaction retain their existing limits. Application consumption, not reader
receipt or semantic progress, renews that deadline.
A connection-local
owner generation gates these observations and rejects queued prior-owner
samples; scope exit disables them. This adds no receive owner, draining, tail
observation, task, or transport policy. Read-to-dequeue and read-to-association
intervals pair observations from the same message and do not establish network
TTFB or response-ID correlation. Selected private attempt timing reuses those
read observations.

All HTTP control-plane operations and the HTTP/1.1 WebSocket upgrade use the
startup-injected shared reqwest/rustls policy. WSS uses CONNECT through the
selected proxy before target TLS; plain WS uses proxy absolute-form. Both paths
disable library environment discovery and direct fallback. The same platform
verifier plus optional additive custom CA covers target and HTTPS-proxy TLS.

A fresh WebSocket path emits one fixed, content-free connecting status and owns
its same-key pool reservation through connection setup. Cancellation and
deadline behavior is specified by
[SPEC-tau-provider-codex-cancellation](SPEC-tau-provider-codex-cancellation.md).

Best-effort WebSocket prewarm uses the same shared pool and cooperative abort
seam from a provider-supervised worker, never the provider event loop. It skips
an already-reserved same-key socket. Profile and session invalidation is shared
with normal transport pool ownership.

One finite inference attempt has one immediate repair budget. A cached dead
socket, exact stale-chain code, or exact connection-limit code may consume that
budget only before semantic model output. Canonical provider codes take
precedence over generic status or prose. Every retry path preserves cumulative
received-byte accounting and reports the first request-send instant exactly
once. After semantic progress, an error is surfaced and tentative output is
cleared above the backend rather than replayed and spliced.

A successful `generate:false` prewarm is chain-eligible only on its exact socket,
profile/mode/cache identity, and lowered request fingerprint. The next request
must preserve the warmed input as an exact prefix, with only a suffix appended.
Mismatch, invalidation, cancellation, stale generation, or another owner drops
the anchor and sends full context. An initial fresh upgrade has its own 30-second
connection bound. After the first prewarm request is sent, its response wait and
any immediate repair connection/response share one absolute 30-second response
deadline. Failed work cannot publish a socket or response id.

Ordinary `previous_response_id` reuse likewise requires the current canonical
prefix through that response to exactly match the prefix represented on its live
socket. Input committed while a response was in flight can precede that response
canonically without existing in its upstream history; such a mismatch drops the
anchor and full-replays on the same socket. A successful replay publishes a new
anchor, while an exact match retains suffix-only incremental reuse.

## Responses modes

Tau uses the startup `codemode` policy to select a Responses mode. If the
policy uses rules, Tau takes the first rule that matches the resolved
`provider/model`. Lite requires exclusive code mode (`codemode: true` or
`mode: exclusive` on the first matching rule) and one of these exact private
ChatGPT model IDs:

- GPT-5.6: `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`
- GPT-6: `gpt-6-sol`, `gpt-6-luna`, `gpt-6-astra`
- GPT-6.1: `gpt-6.1-sol`, `gpt-6.1-terra`
- GPT-6.2: `gpt-6.2-sol`, `gpt-6.2-astra`
- GPT-6.3: `gpt-6.3-astra`

Source evidence: [the Codex model catalog at `ae15db888b`](https://github.com/openai/codex/blob/ae15db888b/codex-rs/models-manager/models.json).
The catalog does not establish live account entitlements. Hybrid and
traditional use Standard.
On forwarded routes, Lite also requires a grant for that exact model at
every hop, independent of each publisher's own mode. The choice applies to
every role regardless of tool grants.

In both modes, Tau sends the durable system prompt as a developer input message
before transcript history, rather than as per-request `instructions`. Chaining
omits the prefix only while the represented prompt still matches.

In Standard, Tau declares tools at the top level, requests parallel tool calls,
and preserves image detail. It leaves out forced all-turn reasoning context and
the Lite marker. In Lite, Tau declares tools in developer input before the
prompt, requests serial tool calls, forces all-turn reasoning context, and
omits image detail. It sends the Lite marker in an HTTP header or in
per-request WebSocket metadata. Retries, reconnect, replay, and previous-response
chaining retain the selected mode without fallback.

Lite advertises `tools:incremental`. Full replay declares the current tools.
A matching socket chain prepends a developer `additional_tools` item to the
suffix for added or changed declarations only. Removal uses the harness notice;
re-adding a removed name declares it again. VCR recording uses full replay
when the catalog changes because replay lacks the socket's previous catalog.

Both modes suppress provider-inline `context_management` for this set of models.
GPT-5.6 and GPT-6 Astra use native standalone compaction in either mode, with a
945,000-token default threshold (90 percent of the shared raw-window default).
The other Lite-eligible models use local-summary standalone compaction.
Compaction eligibility, image support, and Lite compatibility are separate capabilities.
V2 success requires `response.completed` and exactly one
opaque provider compaction item. Tau installs exactly that validated item as
the replacement window and copies no input item from the compacted prefix. The
harness-owned post-cut suffix remains exact and ordered, including facts
accepted while compaction runs. Invalid output installs nothing. Raw
provider sidecars remain intact through durable replacement and cold replay.
The runtime retains compaction-specific rejection only for the exact resolved
credential/account identity. It serializes the first request for each fresh
identity and shares that capability result with concurrent requests. A changed
identity can therefore probe once without clearing any other generation; an
unchanged rejected identity returns locally, and idle runtimes never poll.
Completed opaque reasoning, compaction, and unknown output retains its exact
raw item JSON together with the equivalent structured value. Stream decoding
rejects a completed opaque item when the raw item slice is unavailable, and
request lowering replays the validated raw JSON directly, except for the
direction-specific metadata listed in
[SPEC-tau-provider-codex-streaming-replay](SPEC-tau-provider-codex-streaming-replay.md).
The harness admits only compatible provider-owned material into the request under
[REQ-best-effort-provider-switching](../../../specs/REQ-best-effort-provider-switching.md);
the lowerer does not guess origin or repair foreign opaque JSON.
Older models retain inline context management and Standard Responses.
Standard ChatGPT/Codex Responses routes advertise provider-hosted
web search. The harness selects it separately from client-executed Function and
Custom definitions and snapshots it in each transient provider prompt. Lite
never advertises or lowers hosted search. Completed hosted-call items remain
bounded provider-owned opaque replay data and never enter Tau tool dispatch.

ChatGPT model metadata publishes Tau's raw context-window default as the total
window and a 95-percent effective ceiling as the separate input maximum.
Known GPT-5.6 Sol/Terra/Luna, GPT-6 Astra/Sol/Luna, and GPT-6.1 Sol/Terra share a
1,050,000-token raw default; unknown and legacy models retain 272,000 tokens.
For GPT-6.3 Astra, Tau publishes a total window of 872,000 tokens and an
effective input ceiling of 828,400 tokens (95 percent of the total).
These are local budgeting defaults, not verified private-backend capacities.
Native standalone compaction thresholds derive from 90 percent of the raw window,
while runtime usage, local context limits, and reserve scheduling use the
effective input maximum.

The same model metadata publishes fixed-point equivalent API prices from
OpenAI's basic public pricing table. This estimate deliberately excludes tiers,
service variants, subscriptions, and private-route accounting. Most private
models omit cache prices because public API prices do not establish private
route billing. GPT-6 models deliberately publish all four standard
short-context API-equivalent rates, including cache reads and writes; their
metadata cannot represent the separate long-context tier.

## Prompt-cache identity

First-party ChatGPT/Codex prompt-cache keys are stable per provider base URL, startup-selected Responses mode, and durable
target `AgentId`. Prompt provenance (`PromptOriginator`) is intentionally not part of
the key: a target agent must stay on the same provider cache bucket whether a turn came
from direct user input, extension-originated work, a manager relay, or an agent-to-agent
message.

Any future cache-sharing behavior should be explicit agent metadata (for
example, a reviewed `share_cache_from` design) rather than inferring cache
identity from prompt provenance.

WebSocket pool keys follow the same identity as request `prompt_cache_key` values
so upstream thread/session headers and request bodies target the same cache bucket.
Quota identity remains account/provider based and does not include the mode.
Logical retry cooldowns are harness-owned and scoped to the exact provider
connection, namespace and opaque profile epoch; private account anchors stay
inside the provider.

Provider-visible replay fidelity, sidecar validation, and typed semantic authority are
specified by
[SPEC-tau-provider-codex-streaming-replay](SPEC-tau-provider-codex-streaming-replay.md).

## Model metadata tags

ChatGPT/Codex model publication includes provider-owned capability tags such as
`shell:chatgpt` and `tools:custom-text`. These tags describe the model/backend surface;
the harness owns all policy that maps them to tool alternatives.

## WebSocket turn cancellation

For control-wake priority, typed abort ownership, pool cleanup, and deadlines, see
[SPEC-tau-provider-codex-cancellation](SPEC-tau-provider-codex-cancellation.md).

## Tool definitions

The Responses adapter publishes and serializes both Function and Custom tool types.
Model metadata must continue to advertise both so harness prompt capability truth
matches the upstream request.

## Terminal request rejection

The Responses transport classifies canonical provider error codes before transport recovery.
In particular, `context_length_exceeded` is a typed terminal provider failure across
WebSocket events and non-2xx control-plane responses: it cannot reopen a cached
socket, replay a full request, or enter the logical-prompt retry scheduler.
Unknown stream failures and explicit transient status/code classes retain their existing
retry ownership. Terminal context classification trusts only canonical Responses
envelope `code`/`type` fields; echoed nested fields and provider prose are not
authoritative. Known canonical transient identifiers retain precedence over
deterministic HTTP status classification.

Retry classification remains provider-owned and is exported only as a closed structured
category, saturating attempt, and bounded approximate delay. The harness validates
prompt ownership before projecting those facts to watchers; provider display text and
response bodies are never watcher data.

## External provider trust boundary

This crate sends prompt/tool context to ChatGPT/Codex endpoints and parses provider
responses back into Tau stream state. Treat upstream responses and diagnostics as
crossing an external-provider trust boundary.

Default-on durable-session request and response captures serialize on the
producer and enter the shared
[`tau-provider`](../../tau-provider/specs/ARCH-tau-provider.md) bounded
process-wide FIFO
without waiting. Its detached worker performs zstd compression and filesystem
I/O; overload, worker startup/write failure, and process exit may omit captures
but cannot fail or wait for provider/UI work. The process-lifetime sender has no
shutdown, drain, or join API.

One failed finite Responses attempt submits one private schema-v1
`responses-attempt-failure` capture. The attempt ordinal is one-based per
`AgentPromptId`. Each attempt starts with zero dispatches. The pool assigns wire
index 1, then 2 after transparent repair, only immediately before it dispatches
an actual request envelope. `repair_used` records the independent repair fact,
including a replacement-upgrade failure that never dispatches a second envelope.
Request captures from that finite inference path carry the same
`logical_attempt` and exact `wire_dispatch_index`. Unary compaction captures
omit these fields rather than fabricating inference correlation.

Ordinary inference and native standalone compaction own a private version-0 `tau.cache_diagnostic`
adapter. Durable activity selects metadata by default, independently of the
unchanged default-on exact captures; profile `cache_diagnostics: off` disables
only scalar metadata. Each finite attempt shares a cryptographically random
capture-local identity across exact and scalar records. The attempted enqueue
boundary—not pool checkout, lowering or upgrade—owns dispatch observations.
Observation occurs immediately before enqueue, including failed enqueue to a
closed writer; it does not assert acceptance, successful send or receipt.
Unsent exact requests remain available with a null wire index. A normal attempt
exit emits one best-effort summary, including actual count, typed repair/chain
facts and established raw usage counters. Nothing changes terminal accounting,
provider request shape, retry or cancellation authority.

Metadata contains only bounded allowlisted identities and scalar/closed facts.
No per-item attribution schema is established: its capability is unavailable,
and usage presence reports unsupported attribution shape without deriving an
eligible ceiling. Native compaction uses its own existing finite-attempt ordinal
and reports the final typed outcome after output validation and cancellation,
including pre-dispatch admission failures. Its exact requests and retry-failure
captures share the diagnostic identity. Ordinary and compact WebSocket dispatches
retain bounded original received text before decoding and validation, including
the rejection site, through the existing private response-capture FIFO on success,
failure, and cancellation. Exact-response capability is available for both.
Received-prefix captures are explicitly distinct from synthetic terminal reports;
truncation and terminal acceptance do not claim an unseen upstream continuation.
No capture changes provider outcomes, drains unread data, or authorizes retry.
Entered prewarm/cache-refresh backend calls emit only
scalar operation captures: prompt attribution and both attempt ordinals are null,
and both exact-capture capabilities are false. Explicit refresh preserves its
existing operation ID; ordinary prewarm receives a random operation-local ID.
The shared provider worker owns capacity,
process correlation and loss; the harness remains the opaque persistence owner.

Warm summaries follow backend socket publication, not a later worker deadline
override or authenticated harness terminal acceptance. Busy maps to a
zero-dispatch pre-dispatch failure; installed maps to success without claiming
residency. Profile/cooldown/supervisor rejections before backend entry remain
outside coverage. Available parsed usage is projected without retaining raw
responses; discarded publication results can leave usage unknown. Observation
does not participate in refresh eligibility, preemption, admission, repair,
accounting, or the lifecycle in
[SPEC-provider-cache-refresh-lifecycle](../../../specs/SPEC-provider-cache-refresh-lifecycle.md).

The parser and transport boundaries construct opaque failure evidence before
the error reaches retry policy. The separate redacted `responses-attempt-failure`
projection retains only closed
classification/transport facts, validated codes and IDs, message/reason
presence and lengths, and a bounded structural event shape. They never retain
provider prose, close reasons, raw values, headers, endpoints, proxy/account
data, request/model output, credentials, or raw library errors. Unlike the private
received-response captures above, this projection
is bounded and redacted but remains a private, potentially credential-bearing
artifact. Submission and configurable diagnostic retention reuse the shared
best-effort writer; cleanup defaults to thirty days and may be disabled.
Omission never changes provider execution.
## Streaming status boundary

ChatGPT/Codex output implements
[SPEC-tau-provider-codex-streaming-replay](SPEC-tau-provider-codex-streaming-replay.md)
under the workspace
[SPEC-provider-response-streaming](../../../specs/SPEC-provider-response-streaming.md).
Provider-authored text and tool payloads never become response-stat metadata.
Retry status may contain only the Codex-owned `RedactedProviderDetail`: a
single-line, bounded, known-secret/token-shape-scrubbed projection. It remains
potentially sensitive and is visible to the live UI. The `events.jsonl`,
watcher, and agent-message projections replace it with closed retry category,
attempt, and delay fields and never receive this detail.

## Transient reply hints

Message-envelope `reply` attributes are capability hints, not durable authority.
Responses chaining must not preserve an older server-side rendering after route or
effective-tool liveness changes.
