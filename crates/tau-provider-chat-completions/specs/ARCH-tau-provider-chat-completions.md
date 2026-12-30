# ARCH-tau-provider-chat-completions: tau-provider-chat-completions architecture

Provider output is constrained by [SPEC-provider-response-streaming](../../../specs/SPEC-provider-response-streaming.md).

This crate contains only the OpenAI-compatible Chat Completions wire adapter:
request construction, HTTP/SSE transport, stream parsing, accumulation,
classification, and replay conversion. Serialized profiles, OpenRouter
discovery, model publication, public response sampling, and harness event writes
belong to `tau-ext-provider-builtin`.

An explicit filesystem Unix socket replaces the environment-routed client for
both inference and local summaries. Request construction, SSE processing and
attempt outcomes are otherwise unchanged.

Each dispatched ordinary-inference or local-summary request has a semantic-idle
deadline selected by its profile (five minutes by default) and a non-renewable
thirty-minute absolute deadline. Both include the wait for response headers.
Only newly accepted nonempty assistant text, reasoning text, tool names, or tool
arguments renew the idle deadline. SSE comments, empty JSON or semantic fields,
usage,
status, identifiers, and other content-free activity cannot extend the request.
Cancellation remains checked before deadline classification, and deadline
failures retain the established transport retry classification.

## Exact route compatibility

The extension selects the portable cut points and Tau reasoning efforts a
configured model publishes, and whether the adapter lowers them with OpenAI
spellings or literal spellings.
OpenAI lowering folds extended levels to `high`; literal lowering preserves
`xhigh`. An omit-wire policy publishes one fixed effective server-side effort
without sending `reasoning_effort`; absence of an effort capability publishes
only non-reasoning operation. Provider-specific template switches such as Qwen's
`enable_thinking` remain non-conflicting `extra_body` members.

Transcript replay independently selects `reasoning_content`, `reasoning`, or
both aliases. Qwen routes use both so current vLLM schemas and compatible servers
receive preserved thinking on tool continuations.

An opted-in route may require all system authority to be the one initial system
message. The adapter lowers later System or Developer transcript messages to
chronological enveloped user messages for that route, retaining their canonical
authority without hoisting them into the initial message. Standalone ToolData
also uses a user carrier; only real linked tool results use native tool messages.

Ordinary streams require `[DONE]` or a known finish reason (`stop`, `tool_calls`,
or `length`). Absent or null reasons are compatible with `[DONE]`; bare EOF
without either signal is a retryable transport failure. A known finish freezes
output but allows trailing usage, metadata, and identical finish reasons.
Conflicting or unsupported non-null reasons are terminal protocol errors.

Each tool slot retains its first nonempty ID and name. An omitted or null index
can refer only to a lone slot zero. Ambiguous or conflicting fragments reject
the response, as do populated unnamed calls unless `length` cut them off.

## Typed OpenAI prompt-cache lowering

The extension may opt one exact configured route into typed OpenAI prompt-cache
controls. The adapter never infers this capability from a provider, endpoint, or
model name. Every selected route sends an agent-derived key and explicit `30m`
options. Implicit mode sends no content marker and retains provider-selected
automatic behavior. Explicit mode marks the end of a non-empty system message
with the documented content-block breakpoint. It does not mark conversation or
tool suffixes, so it does not implicitly write a volatile suffix. The standalone
local compactor preserves these ordinary cache fields and appends its instruction
after the unchanged ordinary message prefix. Opaque `extra_body` cannot collide
with these typed top-level members.

## Local summary response validation

Standalone local-summary output uses a compact-only validator over original
stream events before ordinary projection can collapse known terminal/tool shape.
It requires one final `stop` or `length`,
at most one bounded narrative fragment, and independently bounded optional reasoning; tool calls,
recognized refusals, multiple choices, and post-terminal semantic output
reject the attempt. The compact-only state enforces each semantic channel's
selected byte limit before appending a delta and rechecks the completed
projection before release. Both inference and summaries ignore and log additive
fields at envelope, choice, and delta levels. Timings, token traces, scores, and
auxiliary stop metadata do not supply terminal or progress authority and may
repeat before or after completion. Unknown finish reasons are logged and remain
non-successful terminals rather than authorizing incomplete summaries or tools.
The extension sampler exposes only content-free response statistics and existing
status/activity signals while this validation is pending. It never emits local-summary text or reasoning as a
transient delta. The backend returns its validated ordinary output projection to
the built-in extension, whose terminal validator alone wraps the accepted
assembled narrative in the private extension-to-harness envelope on success.
Output-limited fragments remain provisional; same-cut successors replay separate
assistant responses with harness-assembled internal steers, and canonical
continuation capacity rejection discards the chain before original-prefix retreat.
The extension checks nonempty assembled narrative and cumulative channel bounds.
Invalid and canceled
attempts release no semantic output.

## Cache telemetry route capabilities

Persistable ordinary inference and local-summary compaction produce bounded private cache-diagnostic metadata
by default, with an independent startup profile opt-out. Exact captures retain
their existing default, timing, image redaction and bounds; generated attempt
correlation is added to their existing projections. Dispatch metadata observes
the existing callback immediately before polling the send, never a candidate
request. One finite invocation has no local repair and at most one dispatch.
Local-summary records use `standalone_compaction`, the existing prompt identity
and scheduler attempt. Their attempt end describes the backend result before the
built-in extension performs its final narrative validation, so it is not
canonical compaction outcome authority.

Each observed usage member replaces the entire allowlisted diagnostic snapshot
before normalization, including null or malformed members. Absent members leave
the snapshot unchanged. The attempt retains this latest snapshot across later
failure; diagnostics never sum, merge, clamp, or alter canonical accounting.
Cache-counter projection honors the selected exact-route schema below. No
per-item attribution or inferred cache eligibility is available.

The adapter parses cache counters only after the extension selects
`AttemptCompat.cache_usage` for the exact route. DeepSeek hit/miss counters
therefore never become observations merely because a model or endpoint name
looks like DeepSeek. Any selected cache schema requires
`AttemptCompat.stream_options`, which requests the supported terminal streamed
usage member. OpenRouter selects the documented OpenAI-compatible read/write
shape, but its selected upstream can vary; those observations have unknown
residency and never establish a cache policy, renewal, or keepalive operation.

The exact attempt compatibility independently controls `tool_choice`. When the
route omits that control, Auto still sends native tool definitions and relies on
the route's default, while None removes the definitions and selector together.
Parallel-call control is emitted only when the route supports it and the final
request still contains tools.

## Function-call argument replay identity

Chat Completions providers expose function-call arguments as JSON text. The
stream parser must keep the exact provider string in
`ToolCallItem.raw_arguments_json` while also parsing it into
`ToolCallItem.arguments` for validation and tool dispatch.

Assistant tool-call replay must prefer `raw_arguments_json` when present so
provider-visible history preserves argument key order, whitespace, and numeric
spelling. Serializing parsed CBOR is only a fallback for old persisted records or
records that never had provider-wire JSON.

Streamed assistant text and reasoning text are emitted as append deltas only.
Providers publish public content-free byte/duration response stats on
`provider.response_updated_reported.response_stats`. The stats count backend response
bytes received by the provider transport before semantic parsing; they do not
carry provider content and are not transcript data.

The backend reports its dispatch instant immediately before the request send is
first polled and exposes a dedicated timing predicate over accepted typed state.
That predicate includes non-empty assistant/reasoning text and tool name or
arguments, while excluding transport bytes, ids, empty state, and buffered
reasoning delimiters. The extension sampler captures the first qualifying
callback before cadence filtering.

The optional private backend-stage trace measures production request lowering,
the existing single serialization, request dispatch, first decoded body chunk,
decoder work, and first semantic qualification at these same boundaries. It
uses only content-free scalar facts and does not alter public response sampling.

Streaming parsers may receive upstream chunks at arbitrary cadence, but Tau
protocol updates are sampled. The extension response sampler starts when the
finite backend attempt begins. Received stream data advances backend-owned,
prompt-local response byte counters before semantic event handling, while parsed
chunks update the typed progress view. The extension's rate-limited emitter writes
the first non-empty `provider.response_updated_reported` sample as soon as streamed output
is observed, then writes later non-terminal samples only on one-second response
deadlines; later byte changes never bypass that cadence. Each public
`response_stats` pair uses `previous` = the last provider sample actually
emitted for the prompt and `current` = the new cumulative sample. A terminal
flush is the other normal bypass and is allowed immediately before the provider
prompt closes. The harness validates provider ownership and broadcasts these
stats unchanged; UI clients render them directly.

## Transcript replay boundary

Chat Completions replay reconstructs provider-visible history from Tau's
semantic transcript, not from an opaque provider-wire transcript snapshot. Tau
preserves the Chat Completions `messages[]` meaning it needs to continue the
conversation:

- message roles and visible assistant/user/system text;
- assistant reasoning text when a compatible provider exposes it;
- assistant tool calls and terminal tool results;
- raw function-call argument JSON strings, via `ToolCallItem.raw_arguments_json`,
  because providers observe the argument string spelling during replay.

Tau does not currently preserve arbitrary provider-specific assistant-message
fields that are outside those semantics, such as unknown `message` object
members returned by a particular OpenAI-compatible server. Those fields are not
part of the shared Chat Completions transcript contract in Tau. Add an opaque
sidecar only when a concrete provider proves that a specific field is necessary
for replay, cache identity, or correctness; until then, typed semantic transcript
items remain the source of truth.

## Logical retry ownership

This crate executes one finite attempt for `tau-ext-provider-builtin`; it does
not own logical-prompt retry sleeps or attempt limits. Retryable and unknown
remote failures return a structured decision to the built-in provider runtime.
That runtime clears tentative output, reports the finite failure, and releases
its bounded worker slot and full prompt. The harness commits failed-attempt debt,
owns the delay, and admits a fresh successor through content-free credential
preparation before rematerializing current context. Proven deterministic request
failures remain terminal. Cold recovery never replays the old full request.
See [SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md).

An always-on attempt-local scalar observer preserves normalized usage and
diagnostic completion IDs on retryable and terminal failures, including usage-only
and combined usage/error frames. Terminal failure reports include observed
usage but omit diagnostic IDs. Observation is independent of display callbacks
and optional capture.
Missing usage remains unknown, explicit null clears the observed snapshot, and
successors inherit neither usage nor response IDs. This evidence supports accounting, not output acceptance or chaining authority.
The same boundary applies to OpenRouter.

Cancellation is prompt-scoped. Active request and stream waits must observe the
caller's cancellation source; delayed cancellation belongs to the scheduler.

Chat Completions prompt traffic uses async `reqwest` on an attempt-local Tokio
runtime and the provider process's immutable outbound policy. Reqwest does not
rediscover environment proxies or follow redirects; proxy and target TLS share
the platform verifier plus optional additive custom CA. Header and body futures
are polled with the prompt cancellation source;
dropping a canceled future aborts its connection without detaching work outside
the provider concurrency permit. Profile/model discovery uses the same
asynchronous transport and immutable policy, but is not a logical prompt attempt.

## Tool definitions

Chat Completions publishes Function-only model tool support. Request conversion
is fallible and rejects any non-Function definition as an invariant violation;
it must never silently omit one. Configured model capability is exactly empty or
Function-only, and parallel support is valid only for a Function-capable model.

## Typed image tool-result lowering

The adapter lowers typed images only when the extension marks the exact attempt
model as accepting native image tool results. For paired results it emits one `role: "tool"`
message with the original `tool_call_id` and multimodal `content`: normalized
text first, then `image_url` parts containing high-detail canonical data URLs.
This is llama.cpp's documented OpenAI-compatible multimodal tool-result shape;
the OpenAI Chat Completions schema itself promises only text parts for tool
messages, so compatible routes must opt in explicitly rather than inheriting a
provider-wide or model-name-derived default.

An opted-in endpoint must accept canonical images: static WebP (lossy VP8
or lossless VP8L, including alpha), even from PNG or JPEG sources, and PNG
or JPEG retained in history. The adapter sends the canonical bytes without
transcoding. See the [provider setup guide](../../../docs/providers.md#chat-image-format-support)
for llama.cpp decoder requirements.

Attributed background output keeps the chronological `user` fallback. Its
timed envelope precedes `image_url` parts charged to the same request budget.

Image bytes and expanded data URLs share the same 24 MiB and 32 MiB aggregate
request bounds as Tau's Responses lowering. An over-limit image becomes a
bounded omission part. A route without the attempt capability retains a
byte-free text omission marker. Opt-in provider request diagnostics recursively
replace image data URLs with a fixed omission marker before persistence; only
the live outbound request body, not its debug-capture projection, contains the
canonical image data URL.

## Terminal request rejection

Canonical OpenAI-compatible identifiers are extracted in explicit root,
`error`, then `response.error` code/type order for HTTP envelopes. Streamed
errors retain their provider-specific `error.code`, `error.type`, and exact
`error.metadata.error_type` spellings. Across either family, context exhaustion
outranks transient identifiers, known transient identifiers outrank opaque
ones, and provider prose or recursively nested metadata never classifies a
failure. Operation-specific policy then maps this normalized evidence:
context-window rejections are typed terminal failures, deterministic request
4xx responses are terminal, and explicit transport, throttle,
authentication-repair, and server failures remain retryable.

Each finite operation carries its real one-based scheduler attempt, actual wire
dispatch count, backend reachability, and sticky semantic progress. Terminal
reports omit backend metadata when local request construction or route
resolution fails before egress. Private request, response, and HTTP-error
captures include operation plus logical/wire correlation, and failure capture
is finalized once after transport returns.

Retryable classifications feed the harness scheduler's closed structured status;
the harness, not this adapter, owns watcher correlation and fanout.

This crate sends prompt/tool context to OpenAI-compatible Chat Completions
providers and parses provider responses back into Tau stream state. Treat
upstream responses and diagnostics as crossing an external-provider trust
boundary.

Explicitly enabled durable-session request, successful-response, and HTTP-error
captures are serialized by this adapter and submitted to the shared
[`tau-provider`](../../tau-provider/specs/ARCH-tau-provider.md) bounded writer.
Submission never implies persistence; background
zstd compression, filesystem failures, overload, or process exit may omit these
best-effort diagnostics without delaying provider/UI work.

## Streaming status boundary

Providers must not copy raw streamed text, reasoning, or function-call argument
chunks into status text, logs, notices, or UI-only diagnostics. Provider response
stats are public, content-free metadata submitted on transient `provider.response_updated_reported`
events: the backend owns the prompt-local byte counter and the extension owns
sampling and event writes. The extension may emit the first non-empty
previous/current sample promptly, emits later non-terminal samples at no more
than 1Hz, and may emit a final flush. The harness validates ownership and
broadcasts the stats unchanged. Stats must contain only byte counts, elapsed timing, and
routing metadata, never raw provider text, tool arguments, prompt text, or wire
payloads. Parsed `ToolCallItem.arguments` and `raw_arguments_json` remain the
provider/tool replay surface once the tool call is complete.

## Provider error authority

HTTP classification accepts exact identifiers from root `code`, root `type`,
`error.code`, `error.type`, `response.error.code`, and
`response.error.type`, in that envelope order. Streamed error classification
accepts `error.code`, `error.type`, and the well-known
`error.metadata.error_type` provider spelling. These paths accept the exact
`context_length_exceeded` and `exceed_context_size_error` context identifiers
and the bounded retry-class identifier set in
`tau_provider::retry_policy::classify_error_code`.

New structured paths for terminal context or streamed identifier classification
may participate only after review documents their exact field path and bounded
accepted identifiers. Provider prose, unknown identifiers, and arbitrary or
unrecognized nested metadata are non-authoritative in those classifications.
Known accepted transient identifiers override deterministic HTTP status
classification and remain retryable.

Only the closed retry classification and trusted delay hints guide scheduling.
For HTTP and SSE `error.code` equal to `gpu_vram_busy`, the adapter also sends
the harness a display-only diagnosis built from fixed labels and optional
unsigned MiB counts. The initiating UI can show this detail; watchers receive
only structured retry status. Neither receives upstream prose or raw bodies.
