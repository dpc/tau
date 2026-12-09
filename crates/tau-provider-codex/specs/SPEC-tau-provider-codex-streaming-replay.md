# SPEC-tau-provider-codex-streaming-replay: Streaming and replay

This record refines
[SPEC-provider-response-streaming](../../../specs/SPEC-provider-response-streaming.md)
and
[SPEC-tau-proto-provider-data](../../tau-proto/specs/SPEC-tau-proto-provider-data.md).

## Record justification

Codex stream parsing, replay-sidecar preservation, extension sampling, and
protocol publication jointly implement this contract, so no single local
artifact can own it coherently.

## Streaming provider output

Responses streams may deliver visible assistant text, reasoning summaries, large
function-call arguments, or custom-tool input during an agent turn. Providers emit
displayable assistant/reasoning append deltas and final tool-call items, and publish
public content-free response throughput samples on
`provider.response_updated_reported.response_stats`.

The sampler starts when the backend request is dispatched. Lower-layer WebSocket
frame receives immediately advance the prompt-local received byte counter before
semantic parsing, while parsed chunks update pending visible/non-visible deltas.
The provider writes the first non-empty `provider.response_updated_reported` sample as soon as
streamed output is observed, then writes later non-terminal samples only on one-second
response deadlines; later byte changes never bypass that cadence. Each public
`response_stats` pair uses `previous` = the last provider sample actually emitted for
the prompt and `current` = the new cumulative sample. A terminal flush is the other
normal bypass and is allowed immediately before the provider prompt closes. The harness
validates provider ownership and broadcasts these stats unchanged; UI clients render
them directly from provider updates.

For accepted hosted Responses `web_search_call` added/done items, the provider bypasses
the ordinary sampling interval and publishes the existing typed transient
provider-native started/completed status with the upstream call id and generic
display state. The completed upstream item remains an opaque replay sidecar;
the lifecycle creates neither a Tau tool call nor a durable transcript fact.
A repeated hosted action can terminate the response before publishing its
completion. This terminal error authorizes neither replay nor a new sample.

When details arrive, typically on completion, the provider may project a known
action as a display label and supply a query or page URL for the same call's row.
For a query list, it uses the first nonempty query. It bounds and visibly escapes
targets, omits unusable targets and missing or unrecognized actions, and leaves other
action arguments opaque.

The response sampler also captures first semantic output against the backend's
single finite-attempt dispatch instant before rate limiting. Assistant text,
reasoning summary text, completed material opaque reasoning, tool names,
function arguments, and custom-tool input qualify. Call ids, empty items,
compaction, and unknown provider items do not. A transparent pre-semantic socket
repair retains the original dispatch instant and cumulative timing; a scheduled
retry constructs a fresh sampler.

## Replay-sidecar trust boundary

Raw provider replay sidecars are external-provider-authored transcript data. They may
contain provider ids, status fields, annotations, encrypted reasoning blobs, or future
fields that Tau does not understand. Treat them as sensitive provider-visible syntax for
replay/cache fidelity, not as semantic authority.

Replay code must validate the sidecar item kind before reusing raw JSON and must rebase
controlled semantic fields from typed Tau structures. In particular, assistant `message`
sidecars may replay only as assistant messages. Use `MessageItem` as the authority
for model-visible text and recognized phases.

## Replay fidelity

Replay contributes to the same provider-visible cache identity. When replaying assistant
function calls, request construction must prefer `ToolCallItem.raw_arguments_json` so
object key order, whitespace, and numeric spelling match the provider's original
argument string. Serializing parsed CBOR arguments is only a fallback for older
persisted records that do not have the raw sidecar.

Completed reasoning, compaction, and unknown Responses output items must retain
their exact upstream item JSON in `OpaqueProviderItem.raw_json`. The raw JSON
must parse to the same semantic value as `OpaqueProviderItem.value` and match
the enclosing opaque item family. Missing, malformed, contradictory, or
kind-mismatched input rejects structurally before durable output is formed.
Full transcript replay uses the validated raw item directly. It does not
reconstruct items from the structured value or upgrade records that lack raw JSON.

On a compatible route, preserve output item order, new item types, unknown
fields, and unfamiliar message content parts. A completed assistant message
with only unfamiliar parts stays opaque and adds no visible text. Replay an
unrecognized phase string as provider syntax without interpreting it as a
control signal. Leave an absent phase absent. Use typed text and recognized
phases to resolve contradictions. Keep accepted assistant trailers in
model-visible typed text under
[SPEC-provider-history-continuity](../../../specs/SPEC-provider-history-continuity.md).
A genuine semantic edit takes precedence over conflicting raw text and
disqualifies a nonmatching anchor. If the assistant sidecar is invalid,
reconstruct the message from the typed fields.

Codex restricts four members of `internal_chat_message_metadata_passthrough`:
`content_token_count` is output-only; `cell_id`, `executed_tool_calls`, and
`tool_calls_complete` require host attestation. Omit those four provider-supplied
members from requests. Keep sibling members and leave the original durable item
intact. When the request needs no changes to an assistant or opaque item, send
its raw JSON verbatim.

Responses tool-call output items split semantic tool-call routing from provider envelope
fidelity. `ToolCallItem.call_id`, name, type, and arguments remain the validated Tau
fields used for dispatch and tool-result pairing, while
`ToolCallItem.responses_envelope` stores the provider item id/status and unknown
non-structured fields needed to replay `function_call` and `custom_tool_call` items
without changing provider-visible item identity. The sidecar's `extra_fields` is a
parsed CBOR map of JSON object members; it preserves values, not raw JSON
spelling/order, and replay ignores non-map values. Extra fields cannot override rebuilt
structured fields such as `id`, `status`, `call_id`, `name`, `arguments`, or `input`.
Full transcript replay must fall back to the historical `fc_`/`ctc_` id synthesis when
that sidecar is absent.
