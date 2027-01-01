# Event log reference

## Durable publication cut

Tau admits each durable semantic frame and complete in-memory projection before
recording or broadcasting it. Admission rejection is invisible to EventLog,
debug JSONL, subscriptions, and continuation consumers. Filesystem durability
then follows asynchronously in one global FIFO; restart observes the longest
valid durable prefix.

`session.peer_consent_changed` records only the local canonical main's
decision to offer, accept, or revoke consent for one exact peer and offer
generation. The event carries no message and does not confirm current
remote consent.

`session.peer_lane_changed` records a forward, denial, or removal of a local rule
for an authenticated sending session or for one actor within that session.
Replay restores the route policy without delivering a message or restoring a
live peer grant. A denial naming the issuer as target blocks inbound messages;
a worker target blocks only that worker's outbound contact with the source.

`session.channel_route_changed` records changes the canonical main makes to
routing policy for stable native resources. The session projection is
independent of agent branches. Replay restores assignments without selecting
recipients or delivering messages. Live resources are connection-local.

A native route that names the issuer as its target denies inbound messages
and carries neither a current occurrence nor a request. Tau records no event
or retry marker for a denied attempt.

After a route change commits, each affected worker receives a separate local
`agent.message_received` with ordinary activation. The `RouteAssignment` value
identifies the notice by assignment generation for a grant or edit and by a
distinct ID for a removal. Replay preserves historical pull-only receipts without
publishing new notices.

When main assigns a route and forwards an inbound message in the same call,
`current` records the message's sequence in the issuer's journal. The worker
copy is a separate activating
`agent.message_received`, not another native acceptance or remote send.

## External-message reports and canonical facts

Delivered reports and facts may include a positive integer `connection_id` for
compact display instead of `sender_ref`. It grants no routing or sender authority.
Delivered reports and facts may also include plain `display_text` for verbose
transcripts when the delivered `text` contains notation meant for the agent.
Acceptance freezes both display hints at the first occurrence, including absence;
neither participates in retry matching. Canonical sender identity and model text
stay intact.

The harness can add `message_options` to a delivered fact. These names reflect
an authorized send to the exact source at admission. They are display hints,
not grants or retry identity. The harness ignores any report value.

Delivered reports and facts may include an `incoming_notice` snapshot of locally
configured endpoint guidance. The harness namespaces its scope by authenticated
publisher and shows the first nonempty snapshot once per recipient context.
Compaction resets eligibility. The snapshot remains part of immutable acceptance
content even when provider presentation suppresses a repeat. See
[SPEC-external-message-reports-and-facts](../specs/SPEC-external-message-reports-and-facts.md).

A bridge may mark a receive-only delivery with `read_only: true`. The
message envelope omits this hint by default. Retries retain the first hint,
including absence. It neither grants nor revokes permissions.

Message bridges publish transient `message.delivered_reported`,
`message.edited_reported`, `message.deleted_reported`, `message.moved_reported`,
`message.reaction_added_reported`, `message.reaction_removed_reported`, and
`message.sent_reported` events through ordinary `emit`. These reports use normal
interception and live broadcast. A downstream harness consumer replaces the
claimed publisher with the authenticated extension's stable configured name and
publishes the corresponding immutable durable `message.*` fact. There is no
generic transport registration, admission, reply-routing, or send-completion
service.

Each fact carries a claimed Tau agent target, small universal typed fields, and
bounded opaque `extension_data`. Delivered and sent facts establish
publisher-scoped message IDs; edits, deletions, moves, and reactions carry opaque
references to a base fact. Generic consumers do not resolve those references or
interpret extension data. Transport authentication, admission, deduplication,
native routing, reply authority, and send/retry policy remain extension-local.
Edited reports may carry optional `previous_text`, the publisher-reported
immediate native before snapshot after existing identity/admission checks.
Canonical `text` stays the full replacement, including an empty replacement. Each text-changing edit projects a separate,
stateless contextual line-diff
notification identifying the post. Unknown before text or a snapshot over
131,072 bytes yields an explicit
unavailable-before notice and a bounded new-text excerpt; a known empty snapshot
is distinct from unknown. Projection does not coalesce edits, fetch or cache
history, mutate earlier items, or create a second delivery. The escaped edit, any adjacent quote, and current
envelope framing fit within
the same 8,192-byte total. Projection may omit optional provenance
while preserving valid `mentions_self`; canonical mention spans remain relative to
the replacement, while diff metadata omits offsets. After validation, known-equal text produces `item = None` and
`activates = false`,
suppressing the model item and inference wake, even when metadata changed, while retaining
the raw fact, durable sequence, UI and subscriber delivery. Unknown before text
is not equality. Deterministic work limits, rather than elapsed time, bound `similar` line hunks;
a linear fallback marks abbreviated ranges. Long-line windows show byte offsets
and omission markers around the first change. Line-ending changes remain observable. The additive field first shipped in
source SDK 0.37.0 / protocol 25.2; producer adoption is independent of existing
0.36.0 peers.
Message parties may independently carry optional `sender_auth` evidence and the
explicit `sender_trust: untrusted` model qualification. Absence preserves the
normal/default treatment; neither field grants authority or implies the other.

Valid non-suppressed canonical incoming facts immediately request one payload-free
live activation and project as escaped `<message event="…">` external ToolData context
when branch placement permits.
`message.sent` projects as assistant context and never activates by itself.
Replay reconstructs the same projection and uncovered scheduler wakes: finite
advice becomes immediately ready, while exact `Duration::MAX` remains pull-only.
It does not restore extension-private authority. A malformed or unavailable
target cannot veto persistence; deterministic projection failures remain visible
as bounded diagnostics without exposing fact text or extension data.

Delivered and edited facts may carry optional descriptive `reply_context`.
Shared projection renders the admitted body, or the edit notification for an edit,
in `message` and supplied parent text as an adjacent `quoted_message` text part in
the same `MessageItem`.
The quote is not a second delivery, speaker, activation, or source of reply
authority. Facts without this field have no adjacent quote.

The tau bus mostly carries facts: components broadcast what happened, while the
`ui.*` category carries user-intent requests from attached UIs to the harness.
Every event has a dotted name `<category>.<call>` and a typed payload defined in
`crates/tau-proto/src/events.rs`. This selected guide groups the core events by
component (or class of component) that emits them; `events.rs` is the exhaustive
source of truth for every current first-party wire event.

Events are distinct from **messages**: messages are point-to-point protocol
traffic (handshake, subscribe/intercept, `emit`, `deliver`, etc.) and never
appear on the bus or in durable semantic logs. Events are not top-level wire
items; peers send them inside `emit` and receive them inside `deliver`. See
[messages.md](messages.md) for the message-side reference.
Tool registration payloads now include neutral `tags`, and provider model metadata includes model capability `tags`; these are protocol data used by the harness to decide the effective prompt tool surface.

A few categories don't map to a single emitter — those are grouped by the
class of function that raises them.

## Harness (general)

Emitted by the harness daemon itself, mostly for UI-facing status and
for control of the emit/intercept pipeline.

- **`harness.notice`** — A free-form notice from the harness for the user.
  Notices include `kind` (stable machine-readable type), `message`, `level`
  (`critical`, `warning`, `info`, `debug`, or `trace`), and `purpose`
  (`response`, `alert`, or `diagnostic`). Compact UIs show responses and alerts
  and hide diagnostics; verbose UIs apply their notice-level threshold only to
  diagnostics. Critical notices remain defensively visible. Current first-party kinds
  include `extension.config_error`, `extension.optional_skipped`,
  `extension.notice` for harness-authored notices derived from configured-extension
  requests,
  `harness.config_error`, `harness.failure`, `harness.internal_warning`,
  `harness.introduction`,
  `harness.notice`, `harness.replay_error`, `model.selection`,
  `skill.collision`, `ui.prompt_accepted`, and `ui.command_error`. Expected skill-name collisions are
  trace-level notices. The `harness.introduction` kind is sent directly to a
  newly spawned harness's initial conversational UI; it is not published,
  persisted, replayed, or broadcast to attached clients.
  Configured extensions request diagnostics with the point-to-point
  `extension_notice_request` message rather than emitting this event. The harness
  caps critical to warning and publishes a live-only `extension.notice` with
  harness-owned source, kind, visibility, and persistence metadata. Add a
  first-party kind here only when the harness owns and preserves it.
- **`harness.session_dir`** — Announces the current session directory for UIs
  and extensions that need to present or inspect session-local paths. In
  `--ephemeral` mode this carries status `ephemeral` and a display-only
  `<ephemeral>` path because no session directory is written.
- **`harness.ui_dir`** — Announces the UI state directory for UI-facing helpers.
- **`harness.models_available`** — The full provider-published model list
  as `provider/model_id` strings. Re-emitted when provider snapshots change.
- **`harness.roles_available`** — Snapshot of roles currently available from
  effective configuration, including their display descriptions for UIs.
  Optional `details.configured_model` retains the explicit setting even when
  the preview cannot resolve it and `details.model` is absent.
- **`harness.agent_context_initialized`** — Protected transient current-state
  projection for one exact agent initialization, carrying model-listed skills
  and ordered AGENTS.md path/line/byte summaries, discovery revision, degraded
  diagnostics, and installed source-refresh outcomes.
- **`harness.agent_discovery_refresh_requested`** — Protected transient request
  to scan one bound shell source from its actual committed cwd value, correlated
  by session, agent, stable load identity, metadata key, and refresh token. It
  echoes the latest accepted user capture for cwd-only scans. A due-on-use
  full refresh instead recaptures both scopes and replaces that user binding.
- **`harness.session_skills_available`** — Protected transient complete
  validated session skill snapshot for role preflight and manual completion.
  Effective skill sources are tagged as file-backed absolute paths or a
  built-in discriminator; built-in content is resolved by skill name and is not
  carried in projection events.
- **`harness.role_selected`** — Which role is currently selected, plus
  the model it resolves to and that model's context-window size if known.
- **`harness.context_usage_changed`** — Updated input/cached token counts
  and percent-of-context-window for the selected role's resolved model,
  after each agent response that reports usage.
- **`harness.agent_context_usage_changed`** — Updated context-usage snapshot for
  a specific agent, used by UIs that render per-agent context pressure.
- **`harness.provider_quota_changed`** — Harness-validated, transient full
  current-state snapshot of bounded account quota windows and exact model-to-pool
  bindings. Observation timestamps are preserved during late-subscriber catch-up.
- **`harness.efforts_available`** — The selected role's resolved model
  reasoning capability: unsupported, fixed, or an exact portable-to-native
  inward-owned cut-point mapping.
- **`harness.verbosities_available`** — Which output verbosity levels are valid
  for the selected role's resolved model. Empty means no resolved model;
  `[medium]` means the provider does not expose a verbosity knob.
- **`harness.thinking_summaries_available`** — Which thinking-summary modes are
  valid for the selected role's resolved model. Empty means no resolved model;
  `[off]` means the provider does not support thinking summaries.

## Session (harness session tracker)

Emitted by the harness's session tracker. The durable session log is a
membership journal, not a transcript.

- **`session.started`** — Must-pass immutable runtime lifecycle fact: the
  harness started its bound session. Carries `session_id` and an `initial` or
  `resume` reason.
  Registered session context providers react with per-session setup and reply
  with `extension.session_context_ready`; per-agent context providers react to
  `session.agent_loaded` and reply with `extension.context_ready`. Interceptors
  cannot drop or rewrite it. Exact readiness or disconnect from every
  outstanding registered provider completes session initialization before its
  non-renewable thirty-second cap; provider silence and generic traffic do not
  complete or extend the wait. Final readiness and synchronous harness
  finalization take precedence over deadline classification; absolute expiry
  reports `SessionInitTimeout`, not process `StartupTimeout`.
- **`session.shutdown`** — Must-pass immutable runtime lifecycle fact: the
  harness is leaving the current session, emitted before `session.started` for
  the next one or before final harness teardown. Extensions flush or drop
  per-session state. Interceptors cannot drop or rewrite it.
- **`session.agent_loaded`** — Membership fact: a global agent is loaded into
  this session. The first durable membership transition writes this to the
  session log so resume can fold the loaded-agent set. Restored initialization
  restates already-folded membership transiently with a fresh
  `agent_initialization_id` instead of appending a duplicate membership fact.
  Ephemeral agents set `ephemeral: true`; the fact is
  delivered live/replayed while the daemon runs but is memory-only and omitted
  from cold resume. Interceptors cannot drop or rewrite this immutable
  membership fact.
- **`agent.runtime_unavailable`** — Harness-owned transient notification that a
  runtime is no longer available. It removes UI eligibility without changing
  durable membership. A failed first main load can retire a visible runtime
  before membership commits. A previously bound main keeps its binding.
- **`session.agent_unloaded`** — Membership fact: a global agent is no longer
  loaded into this session. Like load facts, this is durable for durable agents
  and memory-only for ephemeral agents. Interceptors cannot drop or rewrite this
  immutable membership fact.
- **`agent.replay_complete`** / **`session.replay_complete`** — Transient,
  harness-owned catch-up boundaries. They are delivered as non-replay frames
  after matching historical facts and before buffered live frames for that
  connection.
  `session.replay_complete.main_agent_id` carries the optional canonical main
  independently of runtime eligibility. `session.agent_loaded.main` binds that
  ID; the harness rejects ordinary unload or replacement of bound main.
- **`agent.timer_presets_applied`** — A durable main-agent timer installation.
  The standard timer extension folds it in journal order with ordinary timer
  operations. If `agent.replay_complete.timer_presets_pending` is true, it waits
  for installation before firing restored timers. A definitive append rejection
  sends live-only `agent.timer_presets_abandoned` instead and releases those timers.
  The harness withholds both tags from 28.0 peers, including prefix interceptors.

Historical load/unload facts are not transcript history. On reconnect/resume the
harness announces the current loaded-agent snapshot, then replays each loaded
agent log once.
Historical selectors choose durable agent facts without a harness-owned
transcript allowlist. The chat UI requests activity transitions and streaming
progress only live, not historically; other subscribers can request durable
lifecycle or observation facts. Current snapshots may precede older journal
mutations of the same name.

When an existing stored agent is loaded into an already-live session,
subscribers may see the live `session.agent_loaded` membership fact before the
per-agent catch-up stream. Restore-aware consumers must treat the matching
replay-marked metadata/history and following non-replay `agent.replay_complete`
boundary as the point at which restored agent state is complete; they must not
publish default/stale agent context merely because the live membership fact
arrived first.
If an `agent.replay_complete` boundary carries `error`, restore-aware consumers
must fail closed for that agent: do not synthesize default restored state or mark
agent context ready from an incomplete replay.

## Agent transcript and prompt lifecycle

Emitted mostly by the harness as it routes UI requests into concrete global
agents. Durable transcript facts are written to the owning agent log, not the
session log. Ephemeral agents use the same event stream while the daemon lives
but keep it in memory only; `agent.started.ephemeral` marks that boundary.

- **`agent.prompt_submitted`** — A `ui.prompt_submitted` request was accepted
  into a concrete agent transcript. Carries `agent_id`, text, originator, and
  user/internal message class. Its harness-owned `inference_activation` flag
  distinguishes checkpoint-governed work from passive or legacy history;
   steered and injected facts use the same default-false marker. The optional
    harness-owned `internal_kind` marks specialized prompt presentation:
    `context_size_alert` identifies an alert delivery for exact-position live
    and replay UI history, while `background_tool_completion` identifies a
    harness lifecycle notice that human UIs suppress. Harness-stamped
    `submission_source` selects routing and source-aware CLI presentation:
   `Extension { name }` renders once as an attributed message,
   `HarnessInternal` is controlled by the default-off internal-prompt setting,
   and `Legacy` preserves hidden internal behavior. `HumanUi` facts keep raw
    canonical text but project as fieldless `<user>...</user>` context.
    Validated harness-authenticated `trusted_internal_spans` select only the
    text ranges that provider projection frames as `<tau_internal>`; absent
    spans leave all bytes as ordinary payload, regardless of source or text.
    Optional `internal_content` retains the original extension body for UI
    display. For Data, it can also hold an audio reference for the provider.
    The field does not determine authority. Replacing the text during
    interception clears the field; older records fall back to canonical text.
- **`agent.prompt_queued`** — A prompt arrived while the agent was busy and was
  queued instead of dispatched. Runtime UI state; not durable transcript truth.
  Live and attach queue projections can mark a reserved output-length slot with
  `retain_on_user_cancel: true`. Unmarked entries are discarded at the accepted
  user-cancel queue cut. The bit says nothing about later dispatch or cleanup.
- **`agent.prompt_steered`** — A previously queued prompt folded into an
  in-flight continuation as a steering user message rather than a fresh turn.
  Its immutable harness-owned `inference_activation` marker is true for
   checkpoint-governed work; missing/default-false values are passive or legacy
   and cannot independently wake replay. It carries the same optional
   `internal_kind` delivery tag and `internal_content` metadata as
   `agent.prompt_submitted` and requires the same harness-stamped `submission_source` and
    `trusted_internal_spans`. The optional typed
   `self_compaction_terminal` is immutable one-shot delivery authority for self
   `compact`; it contains closed status plus request, call, and optional
   transaction correlation, and duplicate delivery is invalid. Old steered
   records without `submission_source` are unsupported.
- **`agent.user_message_injected`** — Synthetic transcript context inserted by
  the harness (for example shell output) and folded
  like user input. It uses the same immutable harness-owned, default-false
  activation marker: false is passive/legacy context and cannot independently
  wake replay. Optional typed `discovery_context` carries a passive current-scope
   listing, initial items, and later updates. The optional `instruction_diffs`
   field stores a typed projection for display. Tau uses a complete diff when
   the model can reconstruct the earlier body and the diff is strictly shorter
   than the full replacement. The receipt keeps the complete body. When discovery
   is present, `text` is empty. Core renders the user envelope and derives
   delivery receipts from the canonical occurrence.
- **`agent.initialization_context_set`** — Durable harness-authored replacement
  DTO carrying model-facing discovery items, frozen effective skills, ordered
  AGENTS.md summaries, and the initialization ID that produced the replacement.
  Every load appends one exact-ID replacement, including unchanged
  effective content refreshed during cold restore. The reducer folds the fact
  into replaceable side state without adding a transcript node. The snapshot is
   not a provider prefix. When ordinary inference resumes after compaction, Tau
   passively redelivers missing instructions without repeating unchanged skill
   ads. An unchanged soft scan does not append another replacement. Tau still
  decodes legacy `agents_message` but no longer produces or materializes it.
- **`agent.prompt_recalled`** — All subscribers remove the latest queued user prompt.
  Only the requesting UI uses the echoed `recall_intent` to recover editable
  text (the original invocation for skills). For initial prompts, the paired
  `agent.prompt_failed` has `recalled: true` and only settles creation.
- **`agent.prompt_rejected`** — Harness-authored transient terminal for one
  ordinary queued prompt that cannot dispatch because provider initialization
  settled with no available models. It carries the owning `agent_id`, the
  user/internal `message_class`, and fixed actionable provider-configuration
  guidance, but no prompt text. It is immutable, must pass interception, and is
  delivered only live; it never enters session or agent journals, semantic
  replay, or provider context. Accepted create-agent initial prompts retain the
  separately correlated `agent.prompt_failed` terminal instead. Because queued
  events have no prompt id, live consumers correlate terminals per agent in FIFO
  broadcast order. Submitted facts remove their matching queue front and retain
  `ctx_id` correlation, so a later `agent.prompt_failed` cannot consume newer
  queued work; otherwise `agent.prompt_failed` or `agent.prompt_rejected`
  consumes the matching user/internal queue front.
- `ui.create_agent` and `ui.prompt_submitted` can carry an optional
  `response_schema` for a correlated user prompt. Tau can include the schema in
  the first `agent.prompt_created` for tool-free ordinary inference. The schema
  serves as a transient decoding hint. Tau leaves it out of the durable start
  and recovery state, and the hint does not guarantee valid output.

- **`agent.prompt_created`** — The harness assembled a provider prompt and
  assigned it an `agent_prompt_id`; payload carries `agent_id`, `session_id`,
  `system_prompt`, its optional renderer-identified prefix length
  `reusable_system_prompt_bytes`, materialized `context`, tools or `tools_ref`,
  model, model params, tool choice, originator/provenance, legacy cache-sharing flag,
  optional UI correlation id, optional inline compaction summary, and an explicit
  inference or standalone-compaction operation. First-party
  ChatGPT/Codex cache routing is stable per target agent and does not split on
  those provenance fields. This is
  transient operational state for the selected provider and live observers. An
  admission-capable provider receives execution authority through the separate
  directed Execute request, not this observer event. The full
  payload never enters semantic persistence and is emitted only by the matching
  prompt-start fact's live post-commit continuation. Existing live
  observer/interceptor visibility remains available, but historical replay and
  `GetAgentPromptCreated` do not reconstruct it.
- **`agent.provider_attempt_prepare_requested`** — Directed content-free
  preparation for an exact admission, episode, attempt, session, model and
  operation. It authorizes credential resolution, not inference.
- **`provider.attempt_admission_reported`** — Transient exact-source Prepared or
  Ready observation. Prepared identifies the profile epoch without reserving a
  worker slot; Ready reserves one slot for single-use execution.
- **`agent.provider_attempt_execute_requested`** — Directed full prompt plus the
  ready admission token. The provider consumes the token once; it cannot reuse it
  for another prompt.
- **`agent.provider_attempt_release_requested`** — Directed release of an unused
  admission token. Cancellation, disconnect and shutdown also retire reservations.
- **`provider.profile_epoch_reported`** — Transient provider-local epoch
  observation. It contains no credential value or credential-derived identity.
- **`agent.prompt_started`** — Durable, content-free prompt materialization fact.
  Carries the prompt id, agent id, session id, model, captured model parameters,
  owning outer-turn id for ordinary inference, operation, originator, and optional
  UI correlation id. It commits after the durable dispatch owner and
  before the matching transient `agent.prompt_created`. Agent-journal replay
  folds it for exact-one materialization and ordinary-inference generation
  authority. Historical subscribers receive it when selected, but replay never
  recreates provider work. Optional `compaction_recall_blob` identifies the
  standalone transaction and its available searchable transcript archive.
  This locator is presentation metadata, not retention or recovery authority.
  The chat UI projects only archive metadata from historical prompt starts; it
  never recreates in-flight activity from them.
  The live delivery envelope can carry `prompt_trigger_fresh`. Before parsing
  output for speech or performing similar side effects, require a live
  `agent.prompt_started` with `prompt_trigger_fresh: true` for the exact
  session, agent, and prompt.
  Skip output from recovered, mixed, or unattributable triggers. Freshness
  describes the triggers in the current harness run, not the prompt's
  historical context or the extension connection. Reattaching the UI does not
  start a new harness run. When an observer disconnects, clear its local
  permits; after reconnecting, skip output if the observer missed its live start.
- **`agent.exec_final`** — A recorded assistant answer from a foreground
  snippet. Tau replays existing answers but no longer emits this event.
  Render `text` as assistant Markdown, including any trailer-like lines.
  Match `agent_id`, `agent_prompt_id`, `outer_turn_id`, `call_id`, and the
  aggregate head `through`. The provider turn still ends with a tool request;
  this answer adds no provider usage.
- **`agent.outer_turn_started` / `agent.outer_turn_finished`** — Durable
  harness-authored boundaries for one non-overlapping accepted activation. They
  carry the stable turn id and session attribution; the start also identifies the
  initiating transcript occurrence and the finish records its terminal disposition.
  A finish may reference the terminal-owned automatic-compaction decision that it
  makes runnable.
- **`agent.state`** — Transient live runtime snapshot for one agent. Carries
  `agent_id` plus `idle`/`running` state so UIs can show work in progress
  without treating it as transcript history.
- **`agent.watches_updated`** — Transient session-local full snapshot of the
  agents watched by one watcher agent. Empty watched sets are valid after a
  disable; late subscribers receive only current non-empty snapshots.
- **`agent.attention_requested`** — The harness emits this transient event
  for an authorized `tau-request-attention` trailer or `request_attention` call.
  It carries `session_id`, `agent_id`, and `reason`. Notification hooks run on
  live delivery. The CLI shows the reason only in the requesting agent's
  transcript when it is visible. Across all views, an active row shows only the
  requester's identity. A new request from the same session and agent replaces
  the row. The next `agent.user_interaction_recorded` for that agent clears it,
  including when Tau accepts queued input or an explicit empty Enter. A live
  `session.agent_unloaded` or `agent.runtime_unavailable` event also clears
  the row without removing the reason from the transcript. Other
  sessions receive best-effort identity-only notices and clears, and their rows
  expire one hour after the latest request arrives. Same-session rows have no
  timeout.
  Requests do not replay on attach.
- **`agent.stats_updated`** — Transient, content-free operational snapshot for
  one loaded agent: binary runtime state, required detailed turn activity,
  current/cumulative tool counters, and latest
  context usage, plus self and inclusive authenticated-creator
  subtree estimated equivalent API costs and current canonical work-status
  phase/title. When present, `inner_turns_total` is the durable count of
  committed ordinary-inference materializations; standalone compaction and
  transport retries do not contribute. An absent field from a minor-skew peer
  means unavailable evidence, not zero. Creator-subtree membership follows only same-session
  `AgentStarted.creator = AgentCreator::Agent`, never metadata
  `parent_agent`. Ordinary estimates reset on restart. On Resume and
  sequence-continuing Initial/New, the harness rebuilds costs from authorized,
  committed standalone accounting facts and authenticated creator edges for the
  same session, including those of unloaded durable members. A descendant
  increment publishes a complete snapshot for it and each loaded creator
  ancestor. It replaces the old delegation-specific progress stream.
- **`agent.runtime_indicators_declared`** *(Tool/Core extension)* — A bounded,
  transient complete replacement of one configured source's ambient indicators
  for a live agent. The harness unions source contributions and clears them on
  source disconnect, agent unload, and final session shutdown. The only current value
  is `timer_scheduled`; declarations never enter replay.
- **`agent.prompt_terminated`** — A prompt ended without an accepted
  `provider.response_finished` (stale or canceled). For a V1-marked ordinary
  inference owner this is a required exact-prompt agent-journal fact: core folds
  it to release deferred placement without adding provider output. Historical
  subscribers receive durable closures when selected. Legacy prompt termination stays
  transient. Canceling exact ordinary checkpointed inference also releases its
  runtime dispatch ownership so a later prompt on the same agent can proceed;
  standalone-compaction ownership remains governed by its durable recovery
  contract, and late provider terminals for the canceled id remain discarded.
- **`agent.prompt_failed`** — Transient terminal for an accepted initial prompt
  that failed before `agent.prompt_created` assigned a provider prompt id. It
  carries the create request id, created agent id, prompt `ctx_id`, failure
  stage, and a bounded sanitized message. It is not replayed.
- **`agent.prompt_prewarm_requested`** — Best-effort provider cache prewarm for
  the next prompt prefix, including ordinary and provider-hosted tool definitions.
  Runtime/provider optimization state; omitted hosted definitions mean none.
- **`agent.compaction_triggered`** — Durable manual or harness-scheduled
  inline compaction request. Providers fold it into inline context management;
  standalone compaction instead begins with
  `agent.standalone_compaction_started`.
- **`agent.compaction_archive_ready`** — Durable, harness-authored locator for
  one successful standalone transaction's searchable transcript. It updates the
  compact row even while idle and on replay; it does not pin the blob or
  start, resume, or repeat inference. This observation is not interceptable.
  Tau can produce this event for a durable agent even in a `tau --ephemeral`
  session. Tau skips archive preparation for ephemeral agents, including
  children that inherit the policy, and when the harness is memory-only.
- **`agent.compacted`** — Durable standalone compaction boundary. Its validated
  ordered replacement window replaces history through its recorded cut while
  the model-visible suffix through `suffix_end` and later branch nodes survive
  exactly once. Every boundary requires the transaction id, cut, suffix end,
  compact prompt id, provider-qualified model, and standalone operation as one
  complete group matching the durable start. Missing ownership fields fail
  decoding and receive no migration or inferred hard-boundary semantics.
  Optional compact-request input/output token counts provide provider-reported
  accounting, not a same-snapshot comparison. The output count measures compact
  item generation, not resulting context. Optional `effectiveness` stores four
  versioned same-snapshot scalar token estimates: prefix and total before
  compaction, and replacement and total after compaction. Both totals share the
  same retained suffix and frozen ordinary system/tools recipe. The UI marks
  estimates with `~` and unknown values with `?`; later continuation usage never
  overwrites them. Absent fields remain absent. Accounting objects under current
  field names fail decoding, while the removed `compacted_input_tokens` alias is
  ignored as an unknown field and therefore supplies no output accounting.
  Optional `compaction_input_bytes` records before/after sizes using the provider's
  ordinary-input encoding for exactly the replaced prefix and replacement.
  It excludes fixed controls and compact instructions. Strict growth stops a
  subsequent automatic compaction when execution needs it again; the harness
  retains this successful boundary. The comparison supplies no token usage. The
  accepted provider report carries the same typed comparison.
  Connection ids are intentionally not
  durable. Either form invalidates any previous-response chain.
- **`agent.display_name_set`** — Durable fact that changes an agent's
  human-friendly display name. Carries `agent_id` and the new non-empty display
  name; UIs use it when rendering agent chips and history.
- **`agent.metadata_set_request`** / **`agent.metadata_unset_request`** —
  Transient-by-default mutation requests accepted from configured extensions and
  attached socket UIs. Valid requests produce separate harness-authored canonical
  facts. If the harness definitively refuses a correlated extension set before
  acceptance, it sends `AgentMetadataSetRejected` to the requesting connection.
- **`agent.metadata_set`** / **`agent.metadata_unset`** — Durable,
  interceptable harness-authored per-agent metadata facts. Keys are strings, values are
  arbitrary CBOR capped at 64 KiB, and `metadata_set` carries an optional opaque
  mutation correlation id plus an `inheritable`
  flag copied to child agents at creation time. Extensions use these facts for
  extension-visible state such as `ext_core-shell_cwd`. A set carrying a
  mutation id is a live commit acknowledgement: interception may rewrite its
  value, but cannot drop it or change its agent, key, correlation id, or
  inheritance flag. Folded metadata snapshots omit the mutation id; selected
  journal mutations retain their recorded payloads. Consumers must use the
  replay marker rather than a mutation id to distinguish historical delivery
  from live commit acknowledgements.
  See
  [`SPEC-agent-metadata-requests-and-canonical-facts`](../specs/SPEC-agent-metadata-requests-and-canonical-facts.md).
- **`agent.started`** — Creation fact for an agent. Durable agents write it to
  their event log; ephemeral agents replay it from memory only. It carries
  optional `parent_agent`; inheritable metadata from that parent is copied into
  the new agent after this fact commits and before the agent is announced loaded.
  Explicit initial child entries win collisions as whole entries, including
  their values and inheritance flags.
- **`agent.user_interaction_recorded`** — Content-free durable fact committed
  when a visible user submission is accepted, including a queued submission that
  may later be recalled. The persisted record supplies the acceptance timestamp;
  prompt text is intentionally not duplicated. Interceptors cannot drop,
  replace, or retarget this fact.
- **`agent.head_moved`** — Durable fact that changes an agent's selected tree
  head after navigation, so future prompts branch from the requested root or
  node target.


## Provider models and execution

Configured provider extensions declare model capability; the harness owns accepted
current model state. Provider backends emit execution events for work routed to
their selected models.

- **`provider.models_declared`** — Transient, mutable replacement declaration from
  a configured provider extension. It lists routes with valid local configuration
  and locally usable credentials after hydration, and is replaced when later
  credential observations change; it does not guarantee remote authentication.
  It enters ordinary exact/prefix interception;
  an extension-supplied persistence request is ignored.
- **`provider.models_updated`** — Transient, immutable harness-authored accepted
  current state derived after a model declaration commits. Its
  `publisher_extension_id` identifies the stable configured provider whose complete
  snapshot is replaced; an empty model list withdraws that provider's state. It
  includes the exact route's accepted prompt-input and native tool-result
  modalities; omitted modality metadata means text-only. The harness then publishes
  an optional runtime-only cache contract with documented TTL shape, renewal,
  quota, prefix-version, and privacy facts. The contract contains no cache key,
  object id, prompt content, timestamp, history, or lifecycle state. It remains
  transient current state and is never reconstructed by cold replay. The harness
  publishes `harness.models_available` and related role/model availability events. Current
  state catch-up synthesizes this canonical event for newly attached live
  subscribers; it is not journal persistence or replay and never regenerates the
  declaration.
- **`provider.model_declaration_diagnostic`** — Transient, immutable
  harness-authored rejection of one malformed entry from a committed provider
  declaration. It identifies the stable publisher and model id and lists every
  closed validation issue found in canonical order. Other valid entries from the
  same declaration remain eligible for `provider.models_updated`.
- **`provider.quota_replace_reported`**,
  **`provider.quota_patch_reported`**, and
  **`provider.quota_clear_reported`** — Transient provider-authored account-quota
  observations. Replacements establish or reconcile an opaque profile epoch;
  patches upsert complete stable-key records; clears request removal of only the
  matching epoch. Reports commit through ordinary interception before the
  harness verifies provider/route ownership, bounds, epoch, and sequence.
  Accepted reports derive the canonical current state defined under
  [Harness general](#harness-general); late subscribers never receive raw
  reports.
- **`provider.prompt_submitted_reported`** — Transient Provider-authored acceptance
  observation. It commits before prompt-owner validation.
- **`provider.prompt_submitted`** — Harness-sourced canonical fact for a valid
  acceptance report. Echoes the originator. Transient.
- **`provider.response_updated_reported`** — Transient Provider-authored live response
  observation. It commits before prompt-owner and routing-identity validation.
- **`provider.response_updated`** — Harness-sourced canonical live response update.
  `deltas` carry newly appended displayable assistant/reasoning text. `status`
  carries provider-authored retry/diagnostic status. `compaction` carries
   provider-side compaction lifecycle and optional backend-neutral `current`/`total`
   activity counts. Neither count establishes standalone success: only its
   canonical transaction terminal may seal an observed unknown total as N/N.
   `response_stats` carries public
  content-free previous/current response-throughput samples for the current
  provider prompt. Providers count backend response bytes at the transport
  receive boundary before semantic parsing and emit stats at the provider's
  rate-limited cadence. The optional
  `first_semantic_output_elapsed_micros` records provider-observed time from the
  finite attempt's first backend dispatch to accepted semantic output; it is
  captured before batching, repeated unchanged, and remains transient. The
  harness validates prompt ownership and routing, then
  broadcasts these updates unchanged; UI clients render stats directly from this
  event. Stats-only updates are valid and transient.
  For ordinary inference, the harness copies `dispatch_to_first_semantic_us`,
  when present, from the matching terminal report to `provider.response_finished`
  or `provider.attempt_failed`. It uses the duration only for accounting,
  whether or not a live update carried it.

- **`provider.response_finished_reported`** — Transient Provider-authored terminal
  observation. The committed report enters prompt correlation and the existing
  response terminal pipeline; it never enters semantic replay. Its separate DTO
  has no final-status acceptance authority.
- **`provider.attempt_failed_reported`** — Transient finite failure evidence for
  the exact materialized attempt, including closed retry class, optional timing
  hint, and available response-local usage, response ID, backend and transport
  measurements. The optional `incomplete_thinking` flag distinguishes an
  unfinished thinking block from other `unknown` failures. The report grants
  neither assistant-output nor response-chain authority.
- **`provider.attempt_failed`** — Harness-only durable failed-attempt fact.
  It closes that prompt without assistant output and records the captured
  episode, cadence and reserved fresh successor. The harness accounts for ordinary failure usage once; standalone execution facts
  own standalone billing. Replay
  rebuilds debt, not the old full request. See
  [SPEC-provider-attempt-retries](../specs/SPEC-provider-attempt-retries.md).
- **`provider.response_finished`** — Harness-sourced durable final assistant output in original
  item order via `output_items`, plus optional response-local usage, provider
  response id, backend metadata, and echoed originator. `output_items` omits
  accepted trailers from transcript prose. The harness records their exact
  typed text in `accepted_trailer_text` for [provider history](../specs/SPEC-provider-history-continuity.md).
  The required
  `final_status_disposition` is harness-authored before publication: `challenged`
  is a durable candidate, not delegated completion; `accepted` excludes that
  challenge but does not override other completion checks. An eligible accepted
  response proves worker completion even before result delivery or detachment.
  Historical canonical responses missing the field are rejected without migration
  or defaults. Protocol 8.0 deliberately requires configured peers to update
  together; provider report payloads retain their prior shape. Terminal request
  rejection may carry a machine-readable `failure_kind`; notably,
  `context_window_exceeded` is independent of bounded display `error` prose.
  Protocol 17.0 distinguishes `encoded_message_too_large` local rejection
  and `websocket_message_too_large` peer 1009. Neither implies token overflow or
  unchanged-request retry. Standalone failures use `message_too_large` for these
  size sources and retain their original canonical terminal.
  Protocol 10.3 optionally carries display-only `error_category` in terminal
  reports and canonical responses. It supplies closed safe diagnostic text, not
  retry, recovery, or watch authority. Omission and unknown future categories
  preserve unclassified presentation; older peers ignore the field.
  Such a rejection may also carry harness-authored `context_limit_telemetry`:
  provider-qualified model and operation, optional provider-reported input
  tokens, optional exact serialized transcript-growth bytes, the advertised
  token window, and a closed observation category. Exact serialized byte growth
  is independent telemetry and is never interpreted as provider token usage.
  Either measurement may be absent independently. The telemetry contains no
  prompt/error/body text and never changes model metadata or thresholds
  automatically. The active explicit threshold and closed policy,
  eligibility flag, and harness action distinguish terminal handling from one
  planned reactive compaction.
  A rejection without nonzero `provider_input_tokens` is classified
  as `insufficient_evidence`; it cannot by itself claim rejection below or above
  the advertised provider limit.
  Usage is absent when every provider counter is unavailable; an explicitly
  reported all-zero usage record remains present zero. Harness-selected
  estimated cost rates and increment are present only with usage, and a
  calculated zero increment remains present zero. Usage covers only this
  response. For totals, sum token counts and cost increments across accounting
  facts. A single terminal does not expose runtime request counts. Optional
  privacy-redacted cache usage carries read/write/miss and token-time storage
  observations, cacheable-prefix and avoided-prefill estimates, refresh reason,
  and expiry confidence, but never prompt content or cache keys. Contradictory
  token classes clamp against total input in read, write, then miss order.
  Successful responses and retryable attempts omit context-limit telemetry. Routed by the harness
  based on the originator.
- **`provider.tool_result`** / **`provider.tool_error`** — Provider-facing
  terminal tool-call completions. These satisfy provider protocol state and
  fold into prompt history, but are not logical UI tool completions. The
  synthetic background placeholder uses `provider.tool_result` only. A validated
  image result may retain its typed bytes in the durable agent transcript and in
  the point-to-point `agent.prompt_created` sent to the selected provider.
   Generic live subscribers receive no image bytes, and historical replay may
   omit provider content entirely; neither generic broadcast nor replay is
   provider-content authority.
   Durable terminals default to `tool_payload`; only harness-stamped
   `harness_dedup_pointer` presentation projects as `<tau_internal>`. Configured
   extensions cannot publish that presentation, and replay/compaction retain it.
  Peer requests routed to harness-internal tools are the explicit exception:
  their loaded-agent correlation is runtime-only, so resulting
  `provider.tool_result` / `provider.tool_error` events remain ownerless and do
  not fold into prompt history.
- **`provider.cache_miss_diagnostic_reported`** — Transient Provider-authored cache
  observation awaiting prompt-owner validation.
- **`provider.cache_miss_diagnostic`** — Harness-sourced canonical diagnostic for a prompt
  with unexpectedly low cache reuse. The harness accepts it only from the
  provider that owns the prompt, and providers emit it before the matching
  `provider.response_finished` closes the pending provider route.
## Tools

Tool events separate extension declarations from harness-owned accepted state,
agent requests, and harness dispatch. The registration lifecycle contract is
[SPEC-tool-declarations-and-canonical-state](../specs/SPEC-tool-declarations-and-canonical-state.md).
Tool specs may classify active calls for detailed turn presentation with the
reserved `tau:turn:manipulator`, `tau:turn:data_fetch`, and `tau:turn:wait`
tags. Calls without one of these tags conservatively classify as manipulator.

- **`tool.registration_declared`** *(Tool/Core; scoped-only Provider extension)* — A tool provider
  proposes a tool
  spec (name, description, JSON-schema parameters, `enabled_by_default`,
  and legacy execution-mode metadata). The declaration is transient and
  interceptable.
- **`tool.unregistration_declared`** *(Tool/Core/Provider extension)* — A provider
  proposes withdrawing one of its owned tools. Like registration declarations,
  it is transient and interceptable.
- **`tool.register`** *(harness)* — Protected canonical state for an accepted
  registration, including configured extension and instance provenance. It is a
  transient, immutable, must-pass lifecycle event with no cold-restart replay.
- **`tool.unregister`** *(harness)* — Protected canonical state for an accepted
  active withdrawal. Unknown or non-owner declarations produce a diagnostic
  instead. It has the same transient, immutable, must-pass, no-replay contract
  as `tool.register`.
- **`tool.request`** *(provider/extension)* — A runtime request to run a
  tool call by id, owner agent id, model-produced name, and CBOR arguments. It
  may come from an agent response or another extension, and can still be
  rejected before any tool provider receives it. Extension-authored
  `call_id`s must be non-empty and globally unique; empty ids or collisions
  with any known live, completed, or durable transcript tool call are refused
  with `harness.notice` only, not a call-id-keyed terminal event. Transcript
  tool-call truth comes from the provider response's `ContextItem::ToolCall`,
  not this routing event. With `persist=true`, the event is persisted in the session restore log,
  not the agent transcript log, so restore handlers can correlate execution
  state without re-running live tool execution.
  Configured Provider, Tool, and Core extensions publish the request through
  ordinary generic Emit; it commits before duplicate-call checks or registry
  routing. `Emit.persist=false` keeps it live-only, while `true` records the
  stable configured publisher in session restore history. Historical delivery
  never routes or executes it.
  See [SPEC-tool-requests-and-routing](../specs/SPEC-tool-requests-and-routing.md).
- **`tool.started`** *(harness)* — The harness accepted and routed a
  tool request. The live broadcast tells the selected tool provider to start
  the call and lets UIs show a generic pending tool row. The event omits
  provider-owned display formatting; the tool provider owns argument parsing
  and presentation. A nested start carries its parent tool call's ID in the
  optional `parent_call_id` field. UIs use the field's presence only to mark
  the row as nested. Codemode child events are
  live only. The harness records ordinary starts in the session restore log,
  not the agent transcript log. Live tool execution handlers must skip
  replayed deliveries and those marked `tool_start_observer`. Since protocol
  30.3 the harness marks every live recipient except the selected execution
  connection, including all subscribers for internal tools. With protocol 29.45, producers use `parent_call_id` to
  identify `exec` children for [capture policy](../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md#terminal-views).
  The event's defaulted
  `invocation_policy` is harness-authored hidden policy frozen with the prompt;
  model arguments and extension `tool.request` inputs cannot relax it. Only
  provider calls correlated with a materialized prompt can carry that frozen
  policy. Cooperative peer `tool.request` traffic has no prompt snapshot and
  receives the default empty policy.
  Protocol 29.58 adds optional `invocation_policy.standalone_search` to bind
  the exact model, access, and context size. Domain restrictions remain in
  `allowed_web_domains`. The built-in provider requires this binding to
  run standalone search.
  For direct calls to an extension advertising a response barrier, the harness
  adds `invocation_policy.response_phase` at dispatch. This field identifies the
  provider declaration and counts preceding barrier declarations on the same
  connection, including rejected ones. Replay never resumes parked work.
- **`tool.rejected`** *(harness)* — The harness rejected a tool request
  before any tool provider was asked to run it. UIs can display this as a tool
  call rejection.
- **`tool.output_reported`** *(Tool/Core/Provider extension)* — Transient ordered text
  observation from an opted-in routed tool. The harness validates the configured
  generation, exact owner, frozen stream policy, contiguous sequence, and finite
  capture budgets before accepting it as source. Local writer admission and a
  committed report do not acknowledge canonical acceptance.
- **`tool.output_updated`** *(harness)* — Protected durable accepted text tied to
  an exact tool declaration occurrence and sequence. The harness places each
  accepted frame in model context once. Native foreground results absorb buffered
  frames and fulfill their wakes; background and historical receipt paths use
  `tool_output` envelopes. Replay and compaction recovery preserve that source.
  Generic live UI payloads can replace earlier previews
  without replacing or dropping canonical source frames. An incremental frame
  can wake an idle agent but cannot interrupt live inference; owner-wide
  `wait.complete_only` masks those wakes, not capture or context inclusion.
  The canonical terminal owns the bounded final tail; it is not another update
  event.
  See [SPEC-streamed-tool-output](../specs/SPEC-streamed-tool-output.md).
- **`tool.result_reported`** *(Tool/Core/Provider extension)* — Transient peer
  report of successful completion. The harness selects the call's
  [terminal view](../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md#terminal-views)
  after interceptors pass or replace the full report. The harness commits
  the selected view before validating the captured configured generation,
  exact routed-call owner, tool-call state, media safety, and foreground or
  background policy. Reports may submit optional typed provider content. Only an
  explicitly image-capable tool on an image-capable selected provider route may
  submit typed image content. A committed report is not itself accepted
  completion.
- **`tool.result_display`** *(harness)* — Protected lightweight
  renderer-facing successful completion. It carries call/tool identity, result
  kind, optional generic `display` metadata, and originator, but no raw result or
  provider content. The protected `provider.tool_result` transcript fact retains
  the validated result, or bounded captured source for an opted-in stream. Live
  publication follows the canonical provider commit, and UI replay derives the
  same display shape from that durable fact. Codemode child terminals are
  live-only. Their harness-owned `display.parent_call_id` identifies the
  calling tool even when the UI did not see the start.
  Replayed results can carry assistant Markdown in the optional
  `display.conversation_text` field. The UI shows it in the
  owning transcript, even when tool rows are hidden. The Markdown does not
  enter provider context, act as a trailer, or complete the turn.
- **`tool.result`** *(harness)* — Protected transient full-result projection for
  non-UI generic consumers. It retains the validated result or bounded captured
  stream source while clearing provider content. Interactive UIs subscribe to
  `tool.result_display` instead; the durable transcript authority remains
  `provider.tool_result`.
- **`tool.error_reported`** *(Tool/Core/Provider extension)* — Transient peer
  observation of logical failure. Error details follow the same interception,
  [view selection](../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md#terminal-views),
  commit, and route/generation checks as `tool.result_reported`.
- **`tool.error`** *(harness)* — Protected canonical renderer-facing failure
  with a message and optional structured details. Provider transcript failures
  use `provider.tool_error`. The raw renderer fact remains outside semantic
  history.
- **`tool.background_result`** / **`tool.background_error`** *(harness)* —
  Successful sandbox results can retain typed images on the final source.
  Subscriber and replay projections omit their payloads.
  Background errors carry a typed `outcome` that distinguishes error from
  cancellation. This outcome survives replay independently of optional
  request-cause evidence. An accepted unsolicited cancellation still yields a
  cancelled wait receipt. The harness sets `restart_repair: true` when it
  closes a background call lost on restart. Only that repair warrants a
  passive interruption notice; producer error text is not evidence of a restart.
  Protected canonical terminal for non-UI consumers when a backgrounded tool
  finishes. Opted-in streams retain bounded captured final text and process
  metadata instead of an unbounded raw body. Other tools retain their
  ordinary terminal payload, from which the harness derives a bounded final
  source occurrence. Successful wait receipts contain an `outcome` of `completed`,
  `error`, or `cancelled`, without a source body. Completion notices
  carry control receipts without payload copies. Callers can inspect saved shell
  output through a reported temporary-file path, when available, and compacted
  accepted text through available compaction transcript archives. UI clients receive the
  separate display projection below. The earlier synthetic provider placeholder also produces
  `tool.result` and `tool.result_display` projections after its canonical
  `provider.tool_result` commit. Once a call has emitted a background placeholder,
  harness-forced cancellation or teardown also completes it through
  `tool.background_error` (and wait background-completion state), not through a
  second transcript-terminal `tool.cancelled`. Only one real background
  completion is valid for a `call_id`: once either `tool.background_result` or
  `tool.background_error` has been recorded, later background completion events
  for that id are rejected during both live append and durable replay.
- **`tool.background_result_display`** *(harness)* — Lightweight UI projection
  emitted after a canonical `tool.background_result` commit and derived the same
  way during UI replay. It omits the raw successful background output; UI clients
  do not receive `tool.background_result`.
- **`tool.progress_reported`** *(Tool/Core/Provider extension)* — Transient peer
  observation of in-flight progress with an optional message, current/total
  counters, and/or complete display state. Tool providers should usually submit
  an initial report immediately after receiving `tool.started`, before expensive
  work. The harness commits and broadcasts the report before validating the
  captured routed-call owner and background state.
- **`tool.progress`** *(harness)* — Protected transient canonical progress. For
  extension-owned calls it derives from a valid committed
  `tool.progress_reported` observation; harness-owned internal tools may publish
  it directly. It uses the harness delivery source and cannot be rewritten or
  dropped.
- **`tool.cancellation_scheduled`** *(harness)* — Protected transient event reporting
  a live cancellation deadline replacement: target call, revision, and delay
  in seconds. Extensions must not cancel or start a timer on this event.
  Only the harness tracks the deadline; replay cannot re-arm it.
- **`tool.cancel_request`** *(harness)* — Effective immediate cooperative request
  to cancel an in-flight call. Interceptors cannot drop or rewrite a request
  triggered by a scheduled deadline. The extension reports the actual terminal.
- **`tool.cancelled_reported`** *(Tool/Core/Provider extension)* — Transient peer
  cancellation observation. It commits before downstream generation, route, and
  call-state validation. The harness captures and bounds any available final text
  independently of the cancelled outcome. Missing text means unavailable; it does
  not remove previously accepted frames.
- **`tool.cancelled`** *(harness)* — Protected canonical fact that a
  non-backgrounded call was cancelled and its foreground transcript tool round
  is terminal. Backgrounded calls that already emitted a placeholder instead
  derive `tool.background_error`. The canonical event uses the harness source
  and cannot be rewritten or dropped. It carries the same defaulted
  `ToolResultPresentation` discriminator as result and error terminals and an
  optional complete-replacement generic `ToolUseState` display. Background
  cancellation preserves that display on its derived background error.

## Actions

Action events carry command/action schema and invocation traffic between
extensions, the harness, and interested UIs.

- **`action.schema_declared`** — An Action-capable configured extension declares
  a complete replacement schema snapshot.
- **`action.schema_published`** — The harness publishes an accepted current
  schema stamped with its logical owner.
- **`action.invoke`** — The harness or UI requests execution of a published
  action by id with CBOR/YAML-compatible arguments and correlation metadata.
- **`action.result_reported`** — The provider reports successful output for
  downstream exact-owner correlation.
- **`action.result`** — The harness returns validated output only to the
  requesting UI. To return a credential, the extension sends a
  `PrivateActionResult` frame instead of publishing `action.result_reported`.
- **`action.error_reported`** — The provider reports a failure for downstream
  exact-owner correlation.
- **`action.error`** — The harness returns a validated or synthesized failure
  only to the requesting UI.

## Extensions

Two sub-classes:

### Extension supervision (harness supervisor)

Emitted by the harness's supervisor as it manages child extension
processes.

- **`extension.starting`** — A child extension process is being spawned
  (instance id, name, pid).
- **`extension.ready`** — The extension's `Ready` message was received
  by the supervisor, which synthesizes this bus event so subscribers can
  observe that the extension is fully online.
- **`extension.exited`** — The child process exited; carries exit code
  and/or signal.
- **`extension.restarting`** — The supervisor is restarting an extension
  (attempt counter, optional reason).

### Extension-emitted

Emitted by extensions to advertise capabilities or interact with the
harness/agent.

Every authenticated configured extension kind may author session-discovery
registration, complete source snapshots, and readiness without a capability;
unconfigured/socket peers may not. Raw events default to `persist=false`, never
enter semantic journals or replay, and commit before projection or wait release.
See
[`SPEC-session-discovery-declarations-and-readiness`](../specs/SPEC-session-discovery-declarations-and-readiness.md).

Every authenticated configured extension kind may also author per-agent
discovery and context events without a capability; unconfigured/socket peers may
not. Registration controls captured wait participation. Values and readiness
must match the current session, loaded agent, and initialization id; per-agent
readiness never releases session initialization. Raw events are
transient runtime observations and never enter semantic replay. See
[`SPEC-per-agent-context-declarations-and-readiness`](../specs/SPEC-per-agent-context-declarations-and-readiness.md).

- **`extension.session_discovery_snapshot_declared`** — A complete transient
  session-baseline source snapshot containing skill candidates and ordered
  AGENTS.md files. Optional sampled modification times are signed microseconds
  from the Unix epoch, so negative values represent pre-epoch files. Empty
  lists atomically clear that source.
- **`extension.agent_discovery_snapshot_declared`** — A complete transient
  source snapshot for one exact session, agent, and
  `agent_initialization_id`. Empty lists atomically clear that pending source.
- **`extension.context_provider_register`** — A transient declaration that commits
  before the extension registers as a
  per-agent context provider that can publish context after
  `session.agent_loaded` and acknowledge with `extension.context_ready`.
- **`extension.session_context_provider_register`** — The extension registers as
  a session-wide context provider that can publish context after
  `session.started` and acknowledge with `extension.session_context_ready`. Registration
  is a transient declaration and commits before provider membership changes.
- **`extension.context_ready`** — A transient acknowledgement that commits before
  releasing the extension's wait for refreshed prompt context for one agent.
- **`extension.session_context_ready`** — An extension acknowledges that it finished
  publishing refreshed session-wide context such as skills and AGENTS.md files after
  `session.started`. The transient acknowledgement commits before it can release session
  initialization; only an effective registered waiter can release the barrier.
- **`extension.agent_context_publish`** — A transient value publication that
  commits before replacing the extension's contribution for a particular
  agent/context key. Registration and loaded-agent membership do not gate raw
  publication.
- **`extension.prompt_fragment_publish`** — The extension publishes a
  prompt-fragment declaration that defaults to transient. Every authenticated
  configured extension kind may publish one. It commits through ordinary
  interception before the harness replaces the source/name prompt-assembly slot;
  declarations are not replayed or synthesized for late subscribers.
- **`extension.internal_prompt_submit_request`** — A narrow extension request to
   submit internal model-classified text to an already loaded agent. Every
  authenticated configured extension kind may publish it; unconfigured/socket
  peers may not. The transient request commits before the harness validates the
   exact live publisher generation and target agent and, when accepted, publishes
   one internal `agent.prompt_submitted` or `agent.prompt_steered` fact stamped
   with the authenticated configured extension name; queued prompts preserve the
   request `ctx_id`. It has no user-message class. Optional typed provenance is
   absent/`internal_prompt` for ordinary
  internal prompts and `timer` for timer wakeups; it grants no additional
  authority and is copied only into content-free `agent.activation_queued`
  classification. The request remains transient, and replay/recovery never
  resubmits it. `tau-ext-utils` uses explicit `timer` provenance. External user messages instead
  enter through bridge `message.delivered_reported` events and the resulting
  canonical `message.delivered` facts.
  With protocol 29.9, one request can carry the ordered messages from a captured
  conversational turn. The harness makes one ordinary internal activation
  decision for the whole turn. Starting with protocol 29.60, the extension can
  attach one audio reference to ordinary Data or to the whole captured turn.
  See [`SPEC-internal-prompt-submit-requests`](../specs/SPEC-internal-prompt-submit-requests.md).
- **`agent.start_request`** — An extension or harness-owned tool asks
  the harness to start a side/sub-agent conversation: instruction text,
  correlation `query_id`, optional requested `role`, optional tool-call
  attribution, and optional extension-supplied human-readable task name.
  Configured extension requests default to `persist=false` and commit through ordinary
  interception before role/parent validation, duplicate route rebinding,
  acceptance/rejection, or child creation. Unconfigured and socket peers may not
  publish them; stale connection or session generations are observation-only.
  Raw requests never enter semantic history.
  Tool-backed delegate requests default to `engineer` when `role` is
  absent; non-tool requests without `role` use the currently selected
  interactive role.
  See [`SPEC-start-agent-requests`](../specs/SPEC-start-agent-requests.md).
- **`agent.start_accepted`** — Post-commit acknowledgement that the harness
  reserved one `start_id` and `agent_id` and now owes either the matching
  inference-dispatch checkpoint or `agent.start_failed`. It does not claim that
  a route, membership, prompt, or provider dispatch exists yet.
- **`agent.start_failed`** — Compact transient canonical terminal for one
  post-accept startup failure. It carries `start_id`, `agent_id`, the failed
  phase, and a stable reason; the requester-directed `agent.start_result` error
  is projected only after this event commits.
- **`agent.start_result`** — The agent's final answer to an
  earlier `agent.start_request`, routed point-to-point back to the
  requesting extension. Carries the same `query_id`.
- **`agent.message_sent`** — Harness-owned immutable sender-side projection for
  a short message an agent sent to another agent. Carries stable `message_id`,
  `sender_id`, recipient (`agent_id` or
  `external_agent { session_id, agent_id }`), optional external
  `sender_notice`, and `message`. Optional `review_recipient` names the intended
  worker when a legacy peer's main accepted the message for review. The field
  does not indicate delivery to that worker. Protocol 29.39 adds optional
  `peer_address` to ordinary peer sends and receives. It records the bare
  session or exact agent address the sender used. `recipient` on sends and
  `recipient_id` on receives identify the agent that received the message.
- **`agent.peer_message_review_updated`** — Harness-owned durable side state in
  the canonical main's journal. Its source names one retained review occurrence;
  its action records immutable approval scope and optional local guidance,
  rejection with an explanation, or authenticated outbound acceptance. It creates
  no provider-context node or activation. Replay restores permissions and receipts
  without performing delivery.
- **`agent.message_received`** — Harness-owned immutable recipient-side
  projection for an agent-to-agent or local CLI message. Protocol 10.4 adds
  optional `cli_origin`: one-way or a single-use final-response address. Its
  presence identifies a CLI caller, not a sender agent; replay preserves the
  policy but never recreates its runtime endpoint. Carries the same stable
  `message_id`, the `sender_id`, optional `sender_session_id` for external
  senders, the receiving `recipient_id`, optional external `sender_notice` and
  recipient-local `recipient_notice`, and `message`. Optional `delivery_delay`
  advises receiver-relative readiness: omitted selects source defaults, exact
  `Duration::MAX` is pull-only, and other durations replace the defaults.
  Local agent-message and watch publication preserves enqueue receipt through
  interception and pending start; CLI publication preserves decoded-frame receipt.
  Pending start retains the receipt-based schedule. Remote callback authentication
  binds source advice and preserves the receiver's decoded-frame receipt.
  If an authorized peer send names a worker and no receive assignment exists,
  canonical main receives the message. In that case, `intended_recipient`
  records the named worker separately from the actual `recipient_id`.
  If a peer uses the exact main address and a route delivers the message to a
  worker, `intended_recipient` records main. A local copy of a peer message
  keeps the original `peer_address` and reports a mismatch against the worker
  that receives the copy.
  Retained review release keeps the original live receipt and advice. On cold
  release, finite advice becomes ready and MAX stays pull-only.
  Optional `peer_review`
  distinguishes inbound and outbound main reviews, separate local decision
  notices, and released worker receives linked to the main journal's durable
  source sequence. Approval
  preserves the original peer identity, body, and notices. UI subscribers filter,
  summarize, or fully display agent-to-agent message projections according to
  `:set show-messages`. The received projection is the sole model payload; local
  senders render in a stable-sender-labelled escaped outer `<tau_internal>`
  envelope and external senders in an authenticated peer envelope. Live
  activation is a payload-free runtime wake. Replay preserves pull-only advice
  and recovers uncovered finite receives as immediately ready, except held
  reviews, which remain explicit release sources. If a side/delegate agent is about to finish, teardown waits until the
  message turn has been dispatched and answered. Interceptors cannot drop or
  rewrite these
   validated projections. Agent display names are deliberately absent from these
   semantic projection fields: UIs may supplement ids from authoritative folded
   metadata without changing message content or routing identity. See
   [agent-messaging.md](agent-messaging.md) for model-facing tool examples.
  Unexpected watched-agent unload also uses this event with
  `kind=watch_lifecycle`, an exactly empty `message`, and the matching structured
  `watch_lifecycle { state, reason }` payload. The payload is present if and only
  if the kind is `watch_lifecycle`.
- **`extension.event`** — Custom extension-defined event with an
  extension-owned dotted name and CBOR payload. The nested name must have
  non-empty category and call segments, and must not use reserved first-party
  categories (`tool`, `action`, `agent`, `extension`, `provider`, `harness`,
  `ui`, `shell`, `session`, or `term`). Every authenticated live configured
  extension kind and attached local UI may publish one; unconfigured,
  disconnected, non-UI socket, and dedicated external-message peers may not.
  The harness commits it through ordinary interception for exact/prefix live
  subscribers. It remains runtime/debug-log state for either `persist` value and
  has no semantic or historical replay unless a separately approved typed event
  is added. Wire delivery does not yet carry authenticated publisher identity.
  See [`SPEC-custom-extension-events`](../specs/SPEC-custom-extension-events.md).

## UI

Emitted by attached UI clients (tau-cli-term, etc.) to express user
intent.

- **`ui.prompt_submitted`** — The user submitted a prompt request for an
  existing agent: session id, text, required `agent_id`, originator (defaults to
  `user`), and user/internal message class. For an authenticated visible-user
  request, the harness durably records the interaction, makes the exact existing
  target `active`, and broadcasts fresh complete stats. After committing the
  interaction for a correlated visible prompt (not a flush), the harness sends
  the requester alone a live `ui.prompt_accepted` notice with `ctx_id` as its
  message. The notice confirms admission for processing. Later prompt
  preprocessing or publication can still fail. The required id is the target;
  textual mentions do not route. Other accepted requests do not mutate
  navigation. During processing, the harness translates requests into durable
  `agent.prompt_submitted` facts and queues or dispatches the prompt.
  Optional `delivery_delay` retains its duration shape (zero means immediate,
  exact `Duration::MAX` means pull-only); omission uses existing source defaults.
  Authenticated visible UI input also accepts `"when_quiescent"` to queue without
  independently interrupting work. It may activate an idle agent or its sole
  input-only wait, but not while other owned calls run. Independently authorized
  continuations can still ingest queued input, including while unrelated background
  calls run. This adds no crash-durable acceptance guarantee.
  For authenticated visible-user requests, exactly empty text with explicit zero
  delay flushes already-admitted selected-branch context through the ordinary
  scheduler. The interaction is recorded, but creates no prompt fact or empty
  provider envelope. Existing pull-only and queued occurrences become ready; future
  source policy, review authorization, tool-output suppression and safe delivery
  cuts remain unchanged. With no pending deliverable content, no turn starts.
- **`ui.prompt_draft`** — A first snapshot is emitted immediately, then later
  edits are coalesced to at most one snapshot per second. The event defaults to
  transient and is used for "user is alive" signals (e.g. notification idle
  reset). The interactive CLI explicitly sends `persist=true`, so accepted
  drafts receive run-local sequencing, live broadcast, and best-effort
  `events.jsonl` publication, but the harness excludes them from semantic
  stores and historical replay for either persistence value. The CLI omits
  prompt content by default;
  set `send_prompt_draft_content: true` in `cli.yaml` or a `cli.d` layer to
  include the current buffer subject to the
  [sensitive-draft policy](../specs/SPEC-ui-prompt-draft-and-focus-events.md#prompt-draft).
  Carries the viewed
  `target_agent_id` when the draft belongs to an existing agent transcript;
  modern producers must set it in that case. Absence means the draft is
  session-level/unscoped, normally the start-new-agent prompt. Legacy peers whose
  payloads predate this field also decode as absent, so future restore/sync
  consumers must not infer the current agent from absence. Only an attached
  socket UI may publish one.
- **`ui.focus_changed`** — Attached terminal UI reports focus gained/lost for a
  session when terminal focus events are available. It is a live subscriber
  observation, not transcript truth; Tau currently has no first-party focus
  subscriber. It defaults to transient, while the CLI currently sends
  `persist=true`. It has the same authority and no-store contract as prompt drafts.
  See
  [`SPEC-ui-prompt-draft-and-focus-events`](../specs/SPEC-ui-prompt-draft-and-focus-events.md).
- **`ui.role_select`** — User requests a role switch. The harness resolves
  the role to a provider-published model at runtime.
- **`ui.agent_model_select`** — User requests a model override for a loaded
  agent. `agent_id` may be omitted only when the harness can unambiguously infer
  the target from session selection/default state.
- **`ui.agent_effort_select`** — User sets or clears a runtime-only effort
  override for a loaded agent. It affects subsequently started prompts, never
  an already-running prompt. Clearing it returns to the current role effort;
  cold reload discards it. `agent_id` has the same target inference rule as
  `ui.agent_model_select`.
- **`ui.role_update`** — User changes or deletes a role. Wire actions are
   `delete`, `set_model`, `set_effort`, `adjust_effort`, `set_verbosity`,
   `adjust_verbosity`, `set_thinking_summary`, `adjust_thinking_summary`,
   `set_service_tier`, `set_compaction_threshold`,
  `set_tools`, `set_enable_tool_groups`, `set_disable_tool_groups`,
  `set_enable_tools`, and `set_disable_tools`. Nullable override setters,
  including `set_tools`, use `null` or omission to clear back to
  model/provider fallback behavior. For `set_tools`, an empty list is an
   explicit empty tool allow-list; the enable/disable vector setters replace
   their corresponding lists, including with empty lists.
   Each `adjust_*` action carries a positive `increase` or `decrease` amount,
   resolves from the role's current effective model value, and saturates at the
   setting's lowest or highest level before storing an absolute override.
- **`ui.shell_command`** — Historical DTO only; rejected at live intake.
  Current user-shell commands use the extension-owned protocol described below.
- **`ui.create_agent`** — UI requests creation of a user-owned agent, optionally
  with the first prompt to append after context loads. The request carries the
  request correlation id, role, initial metadata, optional parent agent, optional prompt correlation id,
  optional `model_override`, optional `effort_override`, and optional
  `ephemeral`; when present, model and effort overrides are installed on the
  loaded agent before its first prompt is queued or routed and apply to all
  prompts for that loaded runtime. They are not durable creation identity and
  disappear on cold reload; persisted prompt parameters continue to record the
  exact effort used by each already-started prompt. `ephemeral: true` keeps the
  agent transcript and session membership memory-only for the daemon lifetime.
- **`ui.create_agent_result`** — Transient requester-directed terminal admission
  result for `ui.create_agent`. It echoes the request and session ids and reports
  either the created agent plus `Absent`/`Queued` initial-prompt admission state
  or a categorized rejection with an optional already-created agent id. `Queued`
  means preprocessing accepted the prompt; it does not assert preprocessing,
  provider submission, or execution success. It is never replayed.
  See
  [`SPEC-ui-create-agent-admission`](../specs/SPEC-ui-create-agent-admission.md).
- **`ui.navigate_tree`** — User typed `:tree <anchor>`, `:tree root`, or the
  expert `:tree node <node-id>` form: move the selected or targeted agent head
  to the resolved root-or-node target so the next prompt branches there.
  Prompt anchors are one-based; UI parsers should encode `:tree 0` as the
  explicit root target before the first prompt.
- **`ui.compact_request`** — User typed `:compact`: request provider-side
  compaction for the selected or targeted agent before the next prompt. A busy
  target now receives `compaction queued` after the target journal records the
  pinned durable intent. The harness claims it at the first provider-closed
  boundary before later ordinary inference. Repeated requests coalesce. A sole
  installed harness-owned wait is still cancelled eagerly so its complete round
  closes before compaction.
- **`ui.cancel_prompt`** — User requests cancellation of a prompt by session,
  optional target agent, and optional prompt id; applies to active or queued
  prompt work when still present.
- **`ui.recall_queued_prompt`** — User requests removing the most recently queued
  user prompt from the selected or targeted agent. Optional `recall_intent`
  identifies the attachment and selection epoch for editing.
- **`ui.set_agent_display_name`** — User requests a durable display-name update
  for a known agent in the session; accepted requests produce
  `agent.display_name_set`.

## Extension-owned shell interaction

Use `!!instance command` to deliver completed output and wake the selected
agent, or `!instance command` for UI feedback only. The instance is mandatory.
The UI discovers extension capabilities and process nonces, then sends exactly
one addressed request. Acceptance timeout means unconfirmed outcome, not a
safe-to-retry failure.

`shellux.request` and `shellux.reply` are opaque, transient custom events defined
by `tau-shell-interaction`, not first-party harness shell events. Endpoints own
discovery, execution, progress, terminal correlation, cancellation, running
snapshots, and path completion. Replies use generic authenticated publisher
metadata; the harness never interprets their payloads.

Generic `extension.activity_lease_request` and `extension.activity_lease_result`
events provide transient, configured-incarnation-owned activity holds. Only a
live harness-attributed `Acquired` result authorizes effects. Requests are
interceptable but immutable; dropped acquisition is not acknowledged. Release
retires an opaque operation ID, and disconnect clears all owner holds. These
events never enter semantic replay. Holds prevent idle shutdown only and have no
expiry. See [SPEC-extension-activity-leases](../specs/SPEC-extension-activity-leases.md).

For `!!`, the extension submits `extension.passive_context_append_request` after
its terminal observation and opts the append into activation. Appends are
passive by default. The harness publishes `agent.passive_context_appended` and
reports commit or failure through `extension.passive_context_append_result`.
OS effects, terminal delivery, and append commit are not atomic. `!` shows
feedback without adding agent context and uses ordinary event and debug transport.

Old `shell.command_progress`, `shell.command_finished`, and their `_reported`
forms remain decodable, but live intake rejects them. Old completed journal
facts still render; new historical output is a generic attributed context entry.
See [SPEC-extension-owned-shell-interaction](../specs/SPEC-extension-owned-shell-interaction.md)
and [SPEC-passive-extension-context](../specs/SPEC-passive-extension-context.md).

## Term (terminal-output side effects)

Targeted at whichever UI is attached and capable of writing escape
sequences to a real terminal. Harness-owned code, authenticated configured
extensions of any kind, and attached local UIs may emit these; unconfigured,
disconnected, and dedicated external-message peers may not. They cross ordinary
interception and commit but never enter semantic history. Terminal UIs subscribe
live-only and reject replay-marked delivery before acting. Components without a
terminal silently no-op. See
[`SPEC-terminal-output-side-effect-events`](../specs/SPEC-terminal-output-side-effect-events.md).

- **`term.osc1337_set_user_var`** — Ask the UI to write an iTerm2
  OSC 1337 `SetUserVar` escape sequence. Producers should validate
  names before emitting the event; the terminal UI validates again and
  skips invalid names as defense in depth. The UI base64-encodes the
  value and tmux-wraps if needed. Useful for surfacing notifications,
  build status, or other state to terminal-side tooling.
- **`term.bell`** — Ask the attached terminal UI to ring/flash according to the
  user's terminal settings. It may become a sound, visual flash, desktop
  notification, or no-op.


## Standalone compaction control

- **`agent.standalone_compaction_started`** — Harness-owned durable transaction
  start. Newly emitted starts capture a provider-valid closed branch cut,
  optional resume watermark, pre-minted
  compact prompt id, provider-qualified model, standalone operation, originator,
  and explicit retry predecessor. A cut never separates a tool-calling assistant
  response from its complete terminal results node. A successor may preserve or
  retreat along the failed cut's ancestor path, but cannot advance, cross
  branches, or replace an existing resume watermark with a sibling branch. New
  successful boundaries repeat the prompt/model/operation tuple for replay
  validation. Historical failed open-prefix starts remain replay-valid only for
  explicit recovery by a normalized successor; their immutable events are not
  rewritten.
  Historical fresh-terminal successors for typed `transient_compaction_exhausted`
  and `local_summary_unusable` failures remain replay-valid, including their
  selection of current provider-closed history and retention of resume ancestry.
  The scheduler creates no such automatic successors after final failure.
- **`agent.standalone_compaction_failed`** — Harness-owned terminal transaction
  failure with a safe categorical reason and retained resume obligation. The
  `transient_compaction_exhausted` reason records bounded retries before accepted
  semantic output. Final failure pauses ordinary inference on the matching model
  and lineage until explicit recovery succeeds. Fresh ordinary terminals, input,
  queue polling, timers, and restart do not lift that pause. A `provider_error`
  failure can carry the provider terminal's `error_category` for display only.
  The field is optional. Historical failures without it remain unclassified.
  Recovery works the same with or without the category.
  `local_summary_unusable` records a clean completed no-tool summary with no
  usable narrative. Its output-free canonical provider terminal commits first.
  It may pre-mint a smaller-prefix successor, with four such successors per
  episode. Once no durable successor remains, exhaustion or irreducibility
  requires explicit recovery; a failed episode never dispatches inference to
  rearm itself.
  A public Responses or Chat Completions local-summary output-limit failure also retains its typed partial output,
  usage, response id, attempt, and backend in a non-context projection; replay
  requires the matching `output_length_exceeded` reason and never treats that
  projection as a replacement window. Raw provider
  diagnostics are deliberately excluded. Eligible Chat Completions fragments
  additionally pre-mint `output_length_continuation` successor identities.
  `automatic_output_length_continuation` starts preserve the failed source cut
  and owner. Grouped provisional responses and harness-framed steers cross the
  transient `agent.prompt_created.local_summary_continuation` seam, not transcript
  context. Only successful assembled narrative becomes `agent.compacted`.
- **`agent.inference_dispatch_started`** — Durable checkpoint committed before
  provider inference dispatch. Its `through` head acknowledges only activation
  nodes represented by that immutable prompt snapshot. A checkpoint without a
  matching durable terminal provider response restores as dispatch-uncertain;
  it is not automatically resent.
- **`agent.tool_dispatch_observed`**, **`agent.tool_backgrounded_observed`**,
  **`agent.tool_wait_observed`**, **`agent.tool_wait_registered`**, **`agent.activation_queued`**,
  **`agent.tool_wait_settled`**, **`agent.tool_cancellation_requested`**, and
  **`agent.tool_terminal_classified`** — Content-free, best-effort runtime
  observations linked by opaque random observation IDs and exact declaration
  references. They validate and attempt bounded nonblocking admission of one
  best-effort journal frame, but do not wait for filesystem I/O or acknowledgement,
  traverse interception, deliver to subscribers, or make runtime outcomes
  depend on append success. Replay is observation-only. A crash, append failure, or selected
  snapshot may leave references unresolved or calls incomplete; consumers must
  not reconstruct missing edges from payload prose, time, or journal adjacency.

## Provider repetition stop reason

`provider.response_finished.stop_reason` may be `continue` for a successfully
completed response that explicitly requests another sampling in the same outer
turn. It records one canonical response/accounting fact, not an outer-turn
finish. Clients must not treat it as final-answer completion. The harness commits
the ordinary successor dispatch checkpoint without synthetic input and limits
additional samplings to 16 using durable selected-branch history.
`MessagePhase::PartialAnswer` (`partial_answer`) independently labels stable
answer text; it does not authorize continuation or finish a turn.

`provider.response_finished.stop_reason` may be `repetition_detected` when a provider aborts a tight exact streaming loop. Such responses have no tool request, use empty `output_items`, and carry a bounded display-only `error`; clients should treat prior transient deltas as cleared when the preceding status update has `clear_response: true`.

`failure_kind: output_too_large` means the provider's completed output could
not fit its report or canonical delivery envelope. The harness clears partial
display, discards the output without executing tools or starting a recovery,
and retains known response-local usage. A discarded manual retry does not
release a shared cooldown. An oversized intermediate update alone does not
fail the prompt: the terminal remains authoritative.

## Watched provider status

`provider.response_updated.status.retry` carries structured retry facts independently of human display text. The harness projects current retry and terminal state as `agent.message_received` with `kind=watch_provider_status`. Its nested `state` is tagged by `phase`; variant-specific required fields prevent retry, recovery, blocked, uncertain, and terminal shapes from being mixed. `recovering_context` is reserved for reactive compaction. The nonzero `agent_watch_retry_notification_threshold` harness setting inclusively suppresses live `retrying` delivery through its configured attempt. Above it, the first occurrence of each retry category produces a live model notification; later same-category attempts only refresh the current snapshot. Zero disables threshold suppression. Per watch subscription, turn generation, and provider prompt, `recovering_context` is delivered once, while each sanitized `blocked` and `dispatch_uncertain` category is delivered once. Terminal failure is always delivered. Initial late-watch snapshots are client-visible but non-prompt; historical attempts are not replayed.

`agent.message_received` also supports `watch_work_status`, `watch_long_wait`,
and `watch_lifecycle`. Work status carries a closed phase, runtime-local status
epoch, optional canonical title of at most 160 UTF-8 bytes, and initial-snapshot
marker. Long-wait delivery carries the work epoch and newly crossed whole-minute
threshold; it is never a late-watch historical snapshot. The harness accumulates
the union of actual monotonic installed-wait intervals within one Working epoch
and emits thresholds at 15, 30, 60, 120, 240, 360, then every 120 minutes.
Current runtime accounting, monotonic timestamps, and crossed-threshold cursors
are not restored; already committed recipient projections remain durable replay
context without restarting timers or live fanout.
Lifecycle delivery is content-free and reports a stopped watched endpoint with
the closed reason `unexpected_unload` or `restored_delegation_route_lost`.

### Reactive context recovery fields

`agent.inference_dispatch_started` requires the provider-qualified `model`,
`operation`, and immutable pre-activation `activation_cut`; its transaction id
remains optional for ordinary inference. Missing ownership fields fail decoding.
`provider.response_finished.interrupted_retry` defaults to false and is
harness-only retry authority, not a provider report field. An output-free Error
with this bit closes an eligible inference interrupted by restart and records a
durable obligation to run fresh inference from committed context. Tau fabricates
no usage or provider observations and does not replay completed tool effects.
Tau also recovers inference owned by a succeeded standalone compaction: it reuses
the replacement without another compaction call, and the fresh inference retains
the open outer turn. Running or failed standalone operations and output-length
lineage retain their separate recovery rules.

`provider.response_finished.recovery_disposition` is harness-authored, defaults
to `none`, and is `reactive_compaction_planned` only for a canonical no-output
ordinary-inference capacity rejection. `compaction_growth_stopped` instead records
renewed capacity need after a strictly larger accepted replacement; the successful
boundary and preserved suffix remain installed.
`agent.standalone_compaction_started.trigger` is required. Explicit `manual`
remains the direct recovery authority.
`automatic_threshold_evidence` carries the uniquely claimed newest ancestral
provider prompt, its nonzero reported input count, the exact crossed threshold,
and threshold source. The obsolete evidence-free `automatic_threshold` form
does not decode. `automatic_policy` uniquely claims a terminal-owned eager decision,
whose evidence carries the same exact fields. `reactive_context_overflow`
carries the failed inference prompt id and claims that planned recovery.
A typed standalone capacity or unusable-local-summary rejection may commit a `context_retreat` successor
plan for any compaction entrypoint; its `automatic_context_retreat` start must
claim that exact plan and strict previous provider-closed cut, including the
replacement alone. An explicit request retains its one delivery owner across
these starts. The first successful prefix completes the request; fresh ordinary
usage or no-output rejection can authorize a new one. The obsolete
`automatic_continuation` form does not decode. `roll_through` remains current
correlation on `automatic_context_retreat`; it does not authorize another
summary after success.
The unusable-summary allowance derives from committed predecessor links across
capacity retreat and output-length continuation; neither mixed chains nor cold
replay reset it. Independent transport/length bounds are not charged against it.
Historical `automatic_preflight_failure` and `reactive_preflight_failure`
records replay as no-provider-dispatch failures. New starts use the selected
provider-closed prefix instead of applying a local historical byte limit.

`provider.response_finished.automatic_compaction_decision` and the corresponding
field on a harness-authored canceled `agent.prompt_terminated` are optional
harness authority. New decisions carry one coalesced eager action identity,
outer-turn identity, resolved model, effective threshold, and exact provider
evidence. Evidence-less legacy decisions remain decodable but cannot start
provider work. A response's assistant node, or a cancellation terminal's parent,
is the cut. The matching outer-turn finish repeats the action identity before a
protected standalone start may claim it.

`provider.response_finished.output_length_disposition` is also harness-authored
and defaults to `none`. An eligible reasoning-only `length` terminal may carry
one `continuation_planned` reservation for its current consecutive
reasoning-only run; its successor checkpoint carries the matching
`output_length_continuation` owner and remains in the same outer turn. A
committed successful selected-branch ordinary response with an accepted
canonical tool-call round rearms the budget, so later runs in that outer turn
may carry another plan with the same fixed ordinal and limit but different
source and successor prompt ids.
The successor response carries `continuation_terminal`. Every `length` terminal
is semantically incomplete. Watch projection uses category `output_length` and
sticky state `terminal_incomplete`; late subscribers see that state, while final
assistant and successful worker notifications remain suppressed.
Clients must display or report incomplete retained reasoning or partial prose
rather than treating it as a successful final answer.
`provider_attempt` is also harness-authored. It defaults to one and records the
finite transport attempt that produced this terminal, independently of the
continuation ordinal. Cold watch restore reads this durable value.

A reserved successor rejected for context carries recovery disposition only.
Its exact post-compaction descendant remains in the lineage. If selection moves
away instead, Tau closes the dormant original branch with steer, owner, failure,
and finish facts without dispatching the successor; the selected sibling receives
only a visible notice. This synthetic failure applies only before the reserved
successor prompt-start commits. After prompt-start, the dispatched owner supplies
the sole terminal even if selection moves elsewhere.
- **`agent.manual_compaction_requested`** — harness-owned durable acceptance of
  UI `:compact` or a model-callable `compact`/`agent_compact` request, including bounded
  request/caller/target/prompt/tool-call/model correlation.
- **`agent.manual_compaction_request_failed`** — exactly one categorical
  terminal outcome when an accepted request cannot reach standalone transaction
  start.
- **`agent.manual_compaction_request_satisfied`** — a successful automatic
  transaction consumed a queued UI intent, avoiding a redundant manual provider
  call.
- **`agent.standalone_compaction_started`** — standalone transaction start; a
  `manual_agent_tool` trigger carries model-tool correlation, while `manual_ui`
  carries the durable queued UI request id.
- **`ui.retry_prompt`** — Correlated request for the harness to resolve the
  selected agent's retry obligation and atomically claim its reserved successor.
  Acceptance precedes fresh credential preparation and permits one delay bypass,
  not a duplicate dispatch or reset attempt count.
- **`provider.retry_prompt_result_reported`** — Correlated transient retry result
  retained for the direct-provider path. A valid report produces only the
  requester-directed UI outcome; builtin harness-owned retry claims do not wait
  for this report or transfer scheduler ownership to the provider.
- **`ui.retry_prompt_result`** — Requester-directed retry outcome, including
  harness-side validation failures and the captured target-agent label.

## Shared agent navigation mode

`agent.stats_updated` is a transient, must-pass, immutable complete operational
snapshot for one loaded agent. Its required `navigation_mode` is independent of
`runtime_state`; its required detailed turn activity reduces response generation,
active manipulator or uncategorized calls, data-fetch calls, wait calls,
scheduled timers, and idle in that precedence order. It also carries the current
canonical work-status phase/title,
self-only `estimated_api_cost`, and inclusive
`creator_subtree_estimated_api_cost`. The subtree field defaults to zero when
decoding older peers and, like every stats field, is transient rather than
  journaled. Its optional `inner_turns_total` derives from existing durable
  ordinary-inference prompt-start facts; it excludes standalone compaction and
  retries, and absence remains unavailable rather than a synthetic zero.
Current snapshots are delivered during catch-up before replay completion.

The optional `queued_context_items` snapshot identifies incoming external base
messages and received inter-agent messages still owned by the scheduler, including
future-deadline, pull-only, and dormant-branch inputs. Selection or explicit
retirement removes ownership. The snapshot is not a provider-delivery receipt,
and its absence means evidence is unavailable. External edits and reactions have
no separate identity in this projection. The CLI uses the snapshot only for
transient `(queued)` header annotations.

UI clients request absolute `set_active`, `set_active_auto`, or `set_suspended`
writes with transient `ui.set_agent_navigation_mode`. The harness validates the
current session and loaded membership, broadcasts a fresh stats snapshot after
accepted writes, and directs `ui.set_agent_navigation_mode_result` only to the
requester. Event-loop order is last-accepted-write-wins. Results are diagnostics,
not cache updates, and have no ordering guarantee relative to snapshots.

An authenticated visible human prompt successfully admitted to an existing
loaded target is an implicit absolute `set_active` write. After the durable
content-free interaction marker succeeds, the harness broadcasts a fresh
complete stats snapshot before queue or dispatch; it does not synthesize a
navigation result. Rejected, internal, extension-originated, or unauthorized
requests do not write. Queue promotion, steering, and replay do not repeat the
write. Same-daemon reconnect sees the current classification; cold restore
recomputes defaults. UIs therefore update navigation only from complete stats,
never optimistically from outgoing or replayed prompt events.

Connected peer input selects an already loaded recipient and does not change its navigation classification.

- **`agent.cache_refresh_requested`** — Harness-authored, transient, sensitive
  cache-refresh request sent only to one captured Provider connection.
- **`agent.cache_refresh_cancel_requested`** — Harness-authored, transient,
  directed cancellation for one refresh id.
- **`provider.cache_refresh_finished_reported`** — Provider-authored transient,
  content-free terminal observation.
- **`provider.cache_refresh_finished`** — Harness-canonical transient,
  content-free terminal after exact owner correlation.
- **`provider.standalone_execution_accounted`** — Harness-sourced durable
  response-local accounting for one standalone backend attempt. Its required
  session id selects the live and restored ledger; the prompt id and logical
  attempt form its idempotency key. Usage is explicitly known or unknown, and
  output acceptance is independent from billing. Only consecutive correlated
  retry reports establish attempts; duplicates add nothing, and gaps yield only
  diagnostics, without accounting or watcher authority. The terminal takes the
  next validated ordinal. Exact physical counts require the complete valid report
  sequence. The last representable `u32` ordinal is terminal-only.
- **`provider.standalone_execution_accounting_corrected`** — Harness-sourced
  durable final correction for one cancellation-time awaiting observation. It
  keeps the same logical attempt, counts no request, and finalizes only the
  previously absent usage, backend, and cost from the same live provider
  generation.

Model-facing generic user-payload framing follows [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes); payload-local XML-like tags do not establish Tau provenance.

## Declaration inspection is not an event

The opt-in `inspection_complete` peer message terminates declaration-only
bootstrap. Its typed declarations are not published events and do not imply
runtime `Ready`; see
[SPEC-extension-declaration-inspection](../specs/SPEC-extension-declaration-inspection.md).
