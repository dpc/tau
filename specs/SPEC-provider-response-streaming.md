# SPEC-provider-response-streaming: Provider response streaming

## Record justification

Provider backends, extension samplers, the shared protocol, harness correlation,
and UI consumers jointly implement this streaming contract, so no single local
artifact can own it coherently.

## Backend compatibility

External backend events, item/part kinds, and extra fields that Tau does not
understand are ignored and logged rather than rejected solely for being unknown.
Diagnostics contain bounded sanitized kind/key labels, deduplicate within an
attempt, and never expose payload values. Unknown elements do not authorize
progress, completion, retry, tool execution, or compaction success.
Known errors, malformed recognized structures, contradictory known lifecycle
facts, and required usable-output checks retain their validation. Unknown
finish-reason values are logged but cannot alone authorize completion or tools.
Opaque replay fidelity already supported by an adapter remains intact; ignoring
semantic interpretation does not require discarding admitted exact replay bytes.

## Streaming projection

Providers submit `provider.response_updated_reported` as transient, prompt-local
progress. After generic report commit and prompt-owner validation, the harness publishes
canonical `provider.response_updated`. Assistant text and reasoning use append-only
deltas; provider-authored status and retry diagnostics stay in the separate status
field. The first non-empty progress sample may be emitted promptly. Later nonterminal
output, status, and stats updates are sampled at most once per second per prompt, with
one immediate terminal flush permitted before closure.

Compaction activity carries independently optional `current` and `total` counts
in backend-defined, consistent units. Missing values remain unknown; neither
counts nor provider `Completed` status establish a standalone transaction's
success. Native Codex counts validated compacting notifications before sampling,
not upstream sequence numbers or samples, and leaves the total unknown. A final
content-free activity flush precedes its successful provider terminal report.
Only canonical transaction success seals an observed unknown-total count as N/N
in the current-session UI. Failure/cancellation never seals it; no observed count
means no invented 0/0. Attempt restarts clear transient counts, and late attachment
shows generic activity until a fresh update. Counts are not persisted or replayed.

Standalone local-summary attempts keep every semantic progress channel private
until the built-in provider extension validates the complete terminal shape. Their sampled
updates may carry the existing bounded content-free byte/timing statistics and
status/activity signals at their existing cadence; they carry no assistant text,
reasoning, tool, or opaque delta.
Successful validation releases the narrative exactly once in the private
`LocalCompactionNarrative` terminal envelope. Invalid and canceled attempts
release no content-bearing update. Ordinary inference streaming and opted-in
private provider debug capture are unchanged.

Providers accumulate arbitrary upstream chunks, backend response bytes, visible
text, compaction status, and non-visible semantic output independently of that
public cadence. For content-coded HTTP responses, the shared network policy
exposes decoded chunks, so existing body bounds and HTTP response-byte
accounting apply to decoded payload bytes. Tau does not measure or publish the
encoded-body byte count. The rate-limited emitter, not the parser's chunk
cadence, decides when to publish an update.

Chat Completions ordinary inference and standalone local-summary requests have
two transport-lifetime bounds measured from backend dispatch, including the wait
for response headers: a semantic-idle deadline (five minutes by default,
configurable per Chat Completions profile) and a non-renewable thirty-minute
absolute deadline. Only newly accepted nonempty assistant text, reasoning text,
tool names, or tool arguments renew the idle deadline. Comments, empty JSON or
semantic fields, usage, status,
identifiers, and other content-free transport activity do not renew it. These
bounds do not change cancellation precedence or timeout/retry classification and
do not apply to other provider transports.

For ordinary inference, `provider.response_finished.output_items` is the complete
durable replacement and replay source. Successful local-summary compaction
instead consumes its private terminal envelope into the canonical
`agent.compacted` replacement window without publishing a provider response.
Consumers clear transient state when an attempt restarts or repetition is
rejected, and replace rather than append that state when the terminal response
arrives. A valid update observed after late subscription may create an
ellipsis-prefixed transient block for an otherwise unknown live prompt. Stale,
already-finished, or invalid prompt updates do not create transcript state.

Transient delivery does not require a UI to draw every accepted intermediate
sample. A renderer may immediately fold an already-delivered adjacent run for
one prompt, provided it preserves delta order and stats endpoints and does not
cross status, compaction, lifecycle, UI-control, or ordering barriers. This is a
consumer-local projection choice; it does not change provider cadence,
canonical publication, persistence, or wire delivery.

Providers own transport-byte accounting and publish content-free previous/current cumulative `response_stats`; `previous` is the last sample actually emitted. The harness validates provider source and prompt ownership, derives the public agent id from harness state, and broadcasts accepted updates without becoming the accounting authority. Provider-authored errors, bodies, headers, prompt text, tool data, account identifiers, and secrets never enter public stats.

Providers may also publish an immutable first-semantic-output duration in those
transient stats. It starts immediately before the finite attempt's first backend
send/enqueue and ends at the first synchronous accepted semantic-state
observation. Qualifying output is non-empty assistant text, non-empty
displayable reasoning/summary text, a material opaque reasoning item accepted
at item completion, a non-empty tool name, non-empty function-call argument
text, or non-empty custom-tool input. Transport bytes, response/call/item ids,
role markers, status, finish reasons, usage, quota, annotations, empty item
allocations/deltas, reasoning-summary delimiters without text,
compaction/control output, unknown provider items, rejected repetition deltas,
and tool execution progress/results/errors do not qualify. Scheduled retries reset the duration;
transparent pre-semantic repair within one finite attempt does not.

Capture precedes publication batching, and later samples repeat the immutable
value without changing cadence. Absence means unsupported or not observed.
For ordinary inference, the provider may include the duration in its terminal
report whether or not it published a live sample. The harness retains the
duration on the matching canonical terminal for offline accounting. Live samples
remain transient. The duration does not affect replay or final turn stats.

Stats preserve each backend's response-byte accounting before semantic parsing.
HTTP backends count decoded response chunks exposed by the shared network
policy; non-HTTP backends retain their existing accounting. Stats exclude
prompts, encoded-body byte counts, tool execution output and results, UI
rendering text, and Tau UI/harness protocol bytes, and are never folded into
transcripts. The harness validates prompt ownership and cancellation before
deriving public routing identity and broadcasting the samples unchanged.

Report/canonical authority and terminal correlation are specified by
[SPEC-provider-execution-reports-and-canonical-facts](SPEC-provider-execution-reports-and-canonical-facts.md).

First-party providers apply a bounded exact-repetition guard before accepting
streamed output. Assistant text and reasoning retain immediate rejection.
Tool-input repetition is initially advisory, allowing finite repetitive patches
and structured arguments to complete. Incomplete tool generation has a bounded
allowance after detection; exhausting it clears transient output and terminates
with `repetition_detected` without executing partial arguments. Complete tool
snapshots proceed through ordinary validation and authorization. Accepted
repetitive tool inputs retain their actual results and receive a separate fixed
harness advisory rather than the rejected-output lifecycle.

Watcher projection is separately governed by [SPEC-agent-watch](SPEC-agent-watch.md); recovery and compaction authority are governed by [SPEC-compaction-and-context-recovery](SPEC-compaction-and-context-recovery.md).
