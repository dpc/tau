# SPEC-tau-cli-provider-stream-rendering: Provider stream rendering

## Record justification

This record owns the non-local streaming-to-settled frame contract shared by provider event projection, transcript state, editor context, and terminal redraw scheduling.

Constrained by [SPEC-provider-response-streaming](../../../specs/SPEC-provider-response-streaming.md).

The live `provider.prompt_submitted` receipt opens an ordinary response's
elapsed-only marker, independently of `provider.response_updated`; Tau-side
admission or queueing does not start that clock. The built-in provider reports
receipt when it accepts the materialized execution request, not while preparing
admission. Later samples retain the receipt-to-sample elapsed time when
available, while byte counts, interval throughput, and first-semantic-output
duration remain provider-owned.

Terminal streaming accumulates `provider.response_updated.deltas` per prompt and provider output index. If a UI sees a delta for an unknown in-flight prompt, it may create a live block with an ellipsis prefix to indicate missed earlier transient deltas; the final `provider.response_finished` replaces live content with complete durable output. Provider status updates are rendered as transient status text and do not enter assistant response accumulation.
Typed provider-native tool status uses the generic `ToolUseState` renderer with
the tool name and standard status, without a provider-specific prefix or
qualifier. The started phase creates a live row; the completed phase updates
that row and keeps it in current-session history. If the prompt ends before
completion arrives, the CLI removes the unfinished row without marking it
complete. These rows do not enter Tau tool state or counters, and cold replay
does not recreate them.

For hosted web activity, the CLI shows `web_search …` while running with no
details. The provider can supply a recognized action label (search, open, or find in
page) in the generic execution-mode field and an optional query or page URL as
the target, typically on completion. The provider bounds and visibly escapes
targets before supplying them; the renderer applies its usual width limits.
Missing or unusable details leave the corresponding fields empty. The provider does not project find
patterns.

At renderer dequeue, the CLI may fold a contiguous, already-admitted run of
ordinary `provider.response_updated` facts for the same agent, prompt, and
originator. It concatenates deltas in delivery/vector order and spans response
stats from the first sample's `previous` to the last sample's `current`, while
retaining the first observed first-semantic duration. Status, compaction,
lifecycle, disconnect, other-event/prompt, and captured local-command
watermarks are barriers. The renderer probes only currently queued work and
dispatches immediately; it never waits to enlarge a run. Consequently,
intermediate states within one folded run need not draw, while canonical FIFO,
queue accounting, and per-frame delivery diagnostics remain exact.

`agent.prompt_started` with `operation = standalone_compaction` identifies a
private compactor stream. The CLI renders a compact content-free progress marker
for that prompt and suppresses its provider reasoning and message updates,
assistant/editor history, and replacement checkpoint. Its matching compacted,
failed, or terminated lifecycle outcome replaces or removes the marker and
forgets the prompt correlation. This local presentation state does not alter
provider events, journals, replay authority, or compaction replacement facts.
Fresh typed activity counts render as N/?, N/M, or ?/M, independently of
provider lifecycle status. Only canonical standalone success may fill an unknown
total from the last observed current count. No count is invented after late
attachment; failure, cancellation, and retries clear the transient count.

Live prompt output inside the terminal active area has a stable semantic order:
thinking, assistant response, provider compaction status, then active tool
summary/tool-call blocks. New live response-side blocks must be inserted before
active tool anchors rather than appended after them, so running tool UI remains
pinned nearest the prompt while assistant text continues streaming. Provider
compaction status trails the response so it remains visible when a long response
fills the viewport.

For an ordinary final in the selected transcript, the CLI stages immutable
terminal projection inputs for a canonical `provider.response_finished`
before publishing the settled UI state. It then retires the live thinking,
compaction, and response blocks; installs settled reasoning, assistant,
compaction, statistics, and tool-placeholder history; and publishes
editor and status state inside one redraw-suppressed transaction. A frame may
therefore contain the complete preceding live state or the complete settled final
state, but never a partial-final mixture. An already-started redraw may finish the
preceding complete snapshot.

A selected standalone-compaction final has no public provider projection to
stage. Its corresponding final transaction atomically retires the private live
prompt state and publishes any applicable content-free lifecycle state.

This cut is terminal-frame atomicity, not global serialization. It does not wait
for or synchronize tool starts, progress, or results, and it does not exclude
mutations from unrelated cloned terminal handles. Such output may join the
settled frame or a later frame. Hidden-transcript finalization stays off-screen
and requests no redraw.
