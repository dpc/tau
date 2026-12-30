# SPEC-tau-cli-transcript-context: Transcript and editor context

## Record justification

Transcript ownership crosses event rendering, per-agent UI snapshots, overview
state, prompt-editor context, durable replay, and harness-owned navigation
requests. These cooperating areas collectively define which visible state
follows an agent or editor and cannot be documented coherently beside any one
renderer or input-loop implementation.

Ordered tool-output updates refresh the existing owning tool block through
generic text payloads. Replacing a display preview does not discard canonical
model context. Updates do not create orphan blocks or
reopen completed calls. Cold attach stages bounded replay/live updates behind
their reconstructed running owner and discards display-only orphans and closed
owners. Terminal descriptors retain bounded final diagnostics without tool-name
special cases. See
[SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).

The terminal UI keeps visible transcript state in renderer fields and detached
hidden-agent presentation models in `AgentUiState`. Response text used by the external
prompt editor's trailer follows the same per-agent snapshot boundary: current and
last assistant response context belongs to the viewed/no-agent transcript, while
prompt-local fields such as previous prompt and trailer recovery stay with the
active input/editor flow.

Live UI blocks that have a distinct start/completion lifecycle must complete in
the same transcript presentation model that rendered their start block, even if
the user switches viewed agents before completion arrives. Hidden completion
folding updates or removes the live block directly in the owning agent or
no-agent model without replacing the actually visible transcript or publishing
hidden prompt-editor context. An unscoped shell command completes by removing
its running row from the original transcript and showing the result once in
the current view. Scoped results stay in the owning agent's transcript.

While an event folds into a hidden transcript, shared input-loop mirrors and
cloned terminal handles must continue to expose and append to the actually
visible transcript. The hidden fold becomes visible only when that transcript is
selected.

The initial no-agent overview is not a durable transcript boundary.
Startup status, action, and extension output that is
visible there is the beginning of the first selected/created agent conversation.
Selecting that first agent therefore adopts the visible no-agent output in place,
without replacing the terminal snapshot or clearing scrollback. Pending no-agent
action completions and extension lifecycle owners are retargeted to the adopted
agent only in this initial no-swap case so later completions update the same
visible conversation.
Normal `tau` startup and its first prompt therefore form one continuous terminal
scrollback: selecting the prompt-created first agent must not perform a full
redraw or wipe the banner, readiness, welcome, or other startup output. Explicit
later transitions such as `:new` and selection of an existing agent retain the
ordinary transcript-swap behavior.

The all-agent overview keeps inter-agent messages and CLI-origin `tau message`
inputs in a session-scoped aggregate and applies the configured `show-messages`
mode. The CLI deduplicates projections by session scope and shared message id:
peer receives use the sender's session rather than the viewing session, and
local projections keep their local scope. `Message`, `WatchResponse`, and
`WatchPrompt` are the only overview content kinds. `WatchProviderStatus`,
`WatchWorkStatus`, and `WatchLongWait` stay in the watcher's transcript.

Any overview entry, including a CLI-origin `tau message` input, protects the
initial snapshot. Selecting or creating the first agent then restores that
agent's own transcript instead of adopting the overview history. The original
sender and recipient projections stay in their respective transcripts; adding
CLI-origin inputs to the overview leaves the recipient's transcript unchanged.

Compact mode reprojects retained `Message` and `WatchResponse`
entries as headers without bodies and omits retained `WatchWorkStatus`
transcript entries; the underlying event and hidden transcript state remain
intact for verbose reprojection.

In compact mode, external-message facts and extension-origin prompts retain a
metadata heading, with no body or reaction payload. A validated Avatar recording
reference appears on its own copyable line in both modes. Prefer readable
participant and conversation labels over opaque IDs. Compact labels may be
abbreviated for display, but are never used as routing identities. Verbose mode
restores the full existing projection. Live delivery, replay, and hidden
transcripts use the same rule without changing provider context.

The CLI appends `(queued)` to the first logical header line of incoming external
base messages and received inter-agent messages while the complete harness
`agent.stats_updated.queued_context_items` snapshot reports scheduler ownership.
The annotation reuses the queued user-prompt marker style and updates in place
in visible and hidden transcripts, including after catch-up and mode changes.
Future-deadline, pull-only, and dormant-branch inputs remain queued until selection
or explicit retirement. Outgoing records and external mutations without their own
projected identity do not acquire the annotation; neither do records without
snapshot evidence. This is UI state, not a change to message bodies or delivery
policy.

Internal prompt facts use their typed `submission_source` at the same live or
replay position. `Extension { name }` renders once as an attributed message;
`DelegatedTask` renders a starting-prompt message, with a header in compact mode
and the custom task body in verbose mode, regardless of `show_internal_prompts`.
The UI removes typed authenticated internal spans before retaining this
presentation. It does not render the assembled bootstrap instructions or parse
envelope-looking task text to infer spans. Live delivery, replay, and hidden-agent
updates use the same projection.

For other internal sources,
typed `HarnessInternal` renders its entire plain payload in the dedicated
`system.notification.payload` style only when the default-off
`show_internal_prompts` setting is enabled in verbose mode; compact mode hides
it. `Legacy` stays hidden. Built-in themes give notification payloads the
same colors as message bodies (`system.info`), using a separate style key for
independent customization. Timer and other internal-notice headings retain the
italic `system.internal_notice` style; their verbose bodies use
`system.notification.payload` without inheriting italics. Typed watch-provider
notifications retain their compact internal-notice presentation without a textual provenance label or the
provider-only outer envelope. Live and initial-snapshot notifications use the
same representation because typed provenance and event state retain that
distinction. The renderer removes only an exact canonical
`<tau_internal>...</tau_internal>` outer frame; partial, nested, nonmatching,
and legacy text remains verbatim. Replay and live rendering use the same
projection. See
[SPEC-tau-cli-agent-message-labels](SPEC-tau-cli-agent-message-labels.md) for
the corresponding typed message classification.
The `internal_kind=context_size_alert` presentation takes precedence and renders
its exact text once in verbose mode. Timer provenance likewise renders its typed
wakeup summary only in verbose mode. Both remain model-facing facts when compact
mode suppresses their human diagnostic projection. Missing tags, `ctx_id`, and prompt text never
imply trusted provenance or special presentation. This behavior is confirmed by
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md).
The `internal_kind=background_tool_completion` lifecycle notice never
renders in the human transcript, even when `show_internal_prompts` is enabled.
This suppression does not apply to untyped or differently typed internal text,
including text with the same spelling.

Visible prompt facts, prompt recall/history, and transcript snapshots render the
raw accepted canonical text. The provider-only `<user>` projection derived from
typed `HumanUi` provenance never enters CLI display, editor state, or navigation
anchors. See
[SPEC-interactive-user-prompt-envelope](../../../specs/SPEC-interactive-user-prompt-envelope.md).

The overview is renderer-local rather than a durable session index. It contains
message projections observed by that CLI plus catch-up projections the harness
replays for agents that are currently loaded when the CLI attaches. Earlier
agent-to-agent messages are absent if both endpoints unloaded; a \`tau message\`
input can be recovered only from the recipient's replay. No extra persistence
or session-wide replay authority exists solely for this presentation.

Explicit `:agent switch none` and `:agent new` after leaving an agent also
create a protected no-agent snapshot, and fresh agents must not inherit output
or pending owners from that explicit global view. Overview is non-interactive
and preserves the attachment's one editable draft. Only `:agent new` or `:new`
turns that same no-agent presentation into the explicit creation composer.
