# Public Responses provider security boundary

Public Responses profiles send complete typed transcripts over explicitly
selected HTTP/SSE or WebSocket transport to an operator-configured endpoint
under the shared outbound network policy
documented in [`tau-provider/SECURITY.md`](../tau-provider/SECURITY.md). Provider
payloads remain untrusted model data. The WebSocket transport applies the
existing 1 MiB limit to each frame and to fragmented-message assembly before
the application receives a complete message; a postassembly event check remains
as defense in depth. Response and SSE-line bounds apply before the parser admits
only supported assistant text, completed reasoning, and Function calls.

The pre-lowered SSE library seam accepts exact request JSON from another local
provider adapter, not directly from operator configuration or provider output.
That adapter owns request policy and prior destination-origin admission. Envelope
validation enforces full replay, SSE and matching model identity; it does not
authenticate arbitrary opaque input or validate provider-specific request fields.
Exact captures keep their existing opt-in, size-bound and redaction policy.

Explicit durable-session debug capture stores the finalized HTTP/SSE request at
its send boundary or the exact WebSocket `response.create` envelope at frame
send. It stores a bounded successful-response event snapshot after validation,
or bounded metadata for non-cancellation failures. WebSocket connection and
upgrade failures therefore have no request artifact; cancellation has no error
artifact; cancellation after request send can leave the already-submitted
request artifact. Disabled capture constructs and submits no capture metadata.
Eligible ordinary and standalone-compaction attempts additionally submit one
closed scalar `provider-attempt-timing` record under the shared provider security
boundary; it contains no raw event or provider prose.

Each private `.json.zst` artifact has a strict 1 MiB uncompressed serialization
ceiling; successful responses separately retain at most 512 KiB and 4,096 raw
events. Oversized artifacts become content-free truncation records. The adapter
recursively omits embedded image data URLs, including those in replay sidecars,
function extras, raw successful events, and opaque HTTP error bodies. It redacts
exact occurrences of the untrimmed configured API key in values and keys, and
replaces an object if redaction would collide two keys. This is not general
secret scrubbing: other provider-controlled prompt and response content can
remain sensitive. Queue pressure, compression, filesystem failure, or shutdown
can omit an artifact. Captures never enter ordinary logs, journals, status, or
UI events.

The parser accepts at most 1,024 distinct provider output indices per attempt.
It rejects an out-of-range index or terminal output array before allocating a
slot, which bounds index-driven heap growth and ordered insertion work. Revisit
this bound when changing the response-byte limit, supported output families, or
provider output cardinality contract.

Every public Responses attempt has finite network work: request, connection,
and response headers have a five-minute bound, then a successful SSE or
WebSocket body has an unextendable ten-minute total bound and a renewable
five-minute semantic-idle bound. Only accepted non-empty assistant or
displayable reasoning text, a completed material opaque reasoning item, a
non-empty Function name, or non-empty Function arguments renews idle time.
SSE comments, WebSocket control frames, transport bytes, status/usage,
allocations, empty/duplicate semantic events, and unknown events do not. This
prevents endpoint keepalives from retaining an otherwise stalled attempt while
preserving cooperative cancellation. Revisit this availability boundary when
changing transport framing, semantic parsing, timeout constants, or
cancellation waits.

WebSocket terminal code, type, or incomplete-reason detail retains its first
128 Unicode scalars. Its public failure diagnostic visibly escapes controls and
terminal-unsafe Unicode into one line while retaining ordinary printable text;
classification and retry inspect the original bounded detail, while display
escaping does not alter recovery. Tau deliberately performs no arbitrary secret
scrubbing, accepting the theoretical risk that an operator-configured provider
reflects sensitive content in that bounded diagnostic. Revisit this boundary
when changing captured fields, the scalar cap, escaping policy, public
diagnostic destinations, or classification/recovery flow.

Validated reasoning is sensitive transcript content. For plain
`reasoning_text`, Tau retains both its displayable full-reasoning projection
and the exact provider item sidecar in the durable response, regardless of
whether the UI's `show-thinking` setting currently displays it. Opaque,
summary-only, and encrypted reasoning retains only the exact provider item.
The sidecar may contain
provider-controlled fields and secrets reflected by model output. Replay
validates its semantic shape but preserves its exact JSON syntax, then sends it
only as part of the next complete transcript to the selected configured public
Responses endpoint.

Malformed, incomplete, or contradictory reasoning never becomes a durable
replay item. The parser also continues to
reject image/file output, custom or hosted tools, and unknown output families.
These validations limit the supported transcript surface; they do not make
provider output trusted or redact reasoning from journals, session inspection,
or other authorized transcript consumers.

Only canonical `response.incomplete` with the exact nested
`response.incomplete_details.reason` value `max_output_tokens` becomes a Length
terminal. Top-level or neighboring identifiers cannot grant that authority, and
only nested `response.id` supplies response identity. HTTP/SSE and WebSocket feed
the same terminal assembler; WebSocket classification must not intercept this
one accepted reason. The adapter reconciles validated partial output and usage
without retrying the unchanged request. The harness retains prose, never executes
a Length-truncated tool call, and grants its one bounded continuation only to
reasoning-only output with provider-native replay authority.

The prepared SSE library seam also permits trusted adapters to select exact
nested incomplete reasons as nonretryable Error terminals. Grok selects only
`max_prompt_tokens` and `max_time_limit`. Those terminals retain validated
assistant prose and accounting, but strip every tool call and all opaque output.
No neighboring identifier grants this authority; generic requests retain the
existing policy. Error status alone does not suppress core tool execution, so
removing all ToolCall items is a required boundary, not an optional display
choice. No Length or context-overflow recovery disposition is attached.

Standalone local-summary compaction records public Responses Length output,
usage, response id, attempt, and required backend identity in a durable
non-context failure projection. It never validates or splices that partial
narrative as a replacement window and never retries it automatically. Revisit
this boundary before accepting another incomplete identifier, changing identifier
locations, retrying output-limited requests, broadening replay-safe reasoning,
executing Length-stopped calls, or exposing standalone partial output as context.

## Typed OpenAI prompt-cache controls

Only an operator-declared exact route may send
`compat.openai_prompt_cache` controls. Tau sends its stable
`tau:<agent-id>` key to that configured external provider, making it a
provider-visible correlation value. Every selected route sends
`prompt_cache_options` with independent mode and TTL. Implicit mode accepts the
provider's automatic breakpoint and possible volatile-suffix cache-write premium;
explicit first-input-text caching is opt-in per-agent multi-turn cost control,
not cross-agent reuse. Tau rejects retired `prompt_cache_retention` rather than
equating its former `24h` retention with the current `30m` TTL.

Only for exact GPT-6.2 Astra and Sol on OpenAI's public `/v1`, the backend
places a renderer-identified prefix in a trusted initial developer message.
The backend never infers a boundary from rendered text or promotes transcript
text. The remainder stays in top-level `instructions`, as does the entire
prompt on other routes or when no boundary is known.
The backend rejects explicit mode locally when no Tau-constructed
non-assistant input-text block exists. Implicit mode supplies no content marker.
HTTP/SSE and WebSocket serialize the same cache policy fields.
