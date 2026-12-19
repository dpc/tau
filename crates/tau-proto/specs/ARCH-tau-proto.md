# ARCH-tau-proto: tau-proto architecture

Protocol 27.0 and unpublished source SDK 0.42.0 add harness-owned finite-attempt
retry and admission contracts. Configured extensions rebuild together; 26.x is
rejected before Configure. The capability, directed grants, raw finite-failure
reports and canonical retry debt follow
[SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md).
This source revision neither publishes SDK packages nor activates a runtime.
The same unpublished revision adds the closed provider failure kind
`repetition_detected` for content-free watch status. Consumers must rebuild
together; the classification does not authorize retries or capacity recovery.

Protocol 26.0 carries original standalone-summary admission clocks to providers
and requires each continuation's admission clock on the wire. Fresh live
summary clocks are nonzero; explicit zero continuation clocks preserve unknown
history. Ordinary prompts and historical summary requests may omit summary time.
Older ChatCompletions providers validate the exact untimed continuation steer
and reject timed steers, so configured extensions rebuild together under the
major-version gate.
The registered envelope serializer formats UTC timestamps. Journal-derived
projection supplies the clock and omits unknown historical times. See
[SPEC-context-output-formatting](../../tau-harness/specs/SPEC-context-output-formatting.md).

Protocol 25.5 extends only UI prompt advice with a typed `WhenQuiescent` policy,
encoded as `"when_quiescent"` alongside the unchanged untagged duration wire shape.
The harness owns current scheduling eligibility; the protocol does not persist
another queue or a busy counter. Older duration-based producers retain their
behavior. Older harnesses cannot decode the new policy, while existing requests
remain usable under best-effort UI skew admission.
See [SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md).

`ContextMessage` and `ContextNotice` are separate producer-owned content types.
Messages carry participant metadata, native relationships, frozen reply context and mentions. Notices carry a descriptive,
open-ended `NoticeRole`. Both own validated custom presentation attributes.
Routing, authenticated source identity, acceptance, review, notice scope and
delivery policy stay in their existing owners.

Agent-message events and peer RPCs carry the complete message value through
authorization, review retention and replay. External delivered-message DTOs
remain boundary adapters: a producer can build shared content and convert it
to a report before the harness stamps its publisher. Legacy compact connection
display IDs retain their suppression and frozen-retry policy; an ordinary
custom `connection_id` attribute has no such policy and participates in semantic
identity. Supplying both forms is invalid.

Protocol 24.0 and source SDK 0.33.0 add typed outbound peer reviews, separate local
decision notices, and main-owned review-decision/completion transitions.
Closed enum additions require configured peers and UIs to rebuild together.
Inter-harness message RPC and journal framing are unchanged. See
[SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

Protocol 23.4 and source SDK 0.32.0 add optional positive integer connection
display IDs to delivered facts. The shared renderer substitutes this compact
handle for the sender reference without changing canonical sender identity.
Acceptance excludes only this new display metadata from the digest and freezes
the first accepted snapshot, including absence. See
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Protocol 23.3 and source SDK 0.31.0 add bounded immutable local endpoint guidance
to delivered facts. Canonical publisher identity namespaces its scope; shared
prompt assembly selects the first nonempty snapshot per active context, while
acceptance compares the complete snapshot. See
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Protocol 23.2 / source SDK 0.30.0 add directed canonical message acceptance.
Configured bridges explicitly opt in; ordinary reports remain unchanged. An
optional canonical marker provides replay-derived idempotency without a durability
acknowledgement. The SDK withholds the new request from unsupported runtimes.
See [SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Injected-user presentation uses a harness-selected optional `SemanticEnvelope`
on trusted spans and their context parts. Missing fields retain historical
internal framing; configured extensions cannot assert span authority. Optional
terminal-capture outcomes add presentation status without changing durable
completion enums. These additive fields do not rewrite journals, change routing
or activation, or reinterpret opaque provider items. Typed agent-message facts
render through current semantic families on live append and cold replay.
See [SPEC-context-output-formatting](../../tau-harness/specs/SPEC-context-output-formatting.md)
and [SPEC-context-output-formatting](../../tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).

Protocol 22.0 adds metadata-bound artifact identities and metadata-only UI listing.
The shared identity type owns bounded filename/MIME fields and streaming hash
framing. Missing historical descriptor identity means payload-only verification;
new Begin operations require the metadata scheme. Configured peers must rebuild
together because old clients hash a different preimage.

Protocol 21.0 separates ordered tool source from native completion receipts.
The protocol owns bounded output/update/final-capture DTOs, exact declaration
references, and the shared `tool_output` envelope. The harness owns canonical
declaration policy and final capture; producers cannot author them. Rebuild
configured peers together; publication and activation remain separate.
See [SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).

New foreground captures use a harness-owned native presentation discriminator.
Typed response composition renders their accepted deferred batches and final
status once; historical stream-receipt terminals retain envelope projection.
This context-delivery correction changes neither producer streaming authority
nor background source delivery.

Protocol 20.1 adds an optional compaction transcript archive locator to
`agent.prompt_started`. The locator carries the accepted transaction and artifact
key for UI reconstruction; it does not change replacement bytes, retention, or
recovery authority. Older readers ignore it; new readers treat omission as unknown.
Rust consumers constructing `AgentPromptStarted` literals must initialize the
field. SDK publication and runtime activation remain separate.

Protocol 19.1 / source SDK 0.27.0 carry optional observational compaction
effectiveness estimates. The accepted boundary stores the four same-snapshot
scalar estimates and estimator provenance; old records default to unknown and old
peers may ignore them. Provider usage, admission, scheduling, and journal framing are
unchanged. See
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md).

Protocol 20.0 / source SDK 0.28.0 accept only fixed 96-bit artifact keys without
an algorithm label. Full-digest public references and old full-key typed records
and receipts no longer decode. Private full-digest object paths remain unchanged.
Peers must rebuild together. SDK publication and runtime activation remain separate.

Protocol 18.0 and source SDK 0.25.0 raise the fixed outer message ceiling to
32 MiB, add Configure artifact limits, and admit original objects up to
512 MiB via existing 1 MiB chunks. Configured peers must rebuild together.
The 16 MiB semantic producer, 8 MiB client queue/admission, 16 MiB debug and
64 MiB durable record ceilings remain independent and unchanged. No archive bytes
enter event logs. SDK publication and runtime activation remain separate.

Protocol 17.0 and source SDK 0.24.0 distinguish local encoded-message rejection
and peer WebSocket 1009 from token overflow. Standalone failures retain a distinct
message-size reason; ordinary terminals can record a growth-stopped recovery.
Accepted compaction reports, canonical terminals, and replacement boundaries carry
an optional before/after ordinary-input byte comparison. Older peers cannot
decode the new enum values, so configured extensions and UI peers must rebuild
together.
Older journals omit the comparison, so size remains unknown. Journal framing is
unchanged; publication and runtime activation are separate.

Protocol 16.8 adds optional canonical-only `interrupted_retry` metadata to ordinary
Error terminals. The field defaults to false; provider reports cannot supply it.
Older peers can ignore it and retain ordinary error behavior. This change requires
no new terminal enum or coordinated extension rebuild. Cold retry authority follows
[SPEC-provider-prompt-materialization-authority](../../../specs/SPEC-provider-prompt-materialization-authority.md).

Protocol 16.7 / source SDK 0.22.0 adds optional diagnostic `BuildIdentity` to
Hello. Missing metadata remains unknown; older readers may ignore it. This adds
no events, replay requirements, or admission authorities.

Protocol 16.6 and source SDK 0.21.0 carry optional `MessageLinks` on delivered,
edited, and sent reports and facts. Projection exposes publisher-scoped root,
previous, and immediate-reply IDs alongside the message's own `message_ref`;
bridge-owned read tools resolve them under current policy without granting write
authority. Older readers may ignore links. See
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Protocol 16.4 carries optional descriptive native reply context on delivered and
edited reports and facts. Shared projection produces adjacent `message` and
`quoted_message` text parts in one `MessageItem`; sender, activation, and tool
ownership remain those of the outer delivery. The proto/client source SDK 0.19.0
includes the field. Older readers can ignore it; absent fields preserve prior
projection. See
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Protocol 16.3 carries optional descriptive native mention evidence on delivered
and edited reports and facts. The shared projection maps optional validated body spans
to stable opaque participant identities without rewriting message text or changing
activation or authority. Proto/client source SDK 0.19.0 exposes the fields;
publication and producer adoption remain separate.
See [SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Protocol 16.2 adds optional discovery snapshot items, canonical passive delivery
receipts, and full initial preview content. Ordinary provider context and typed
tool results retain their existing shapes. Older observers may omit
discovery-only presentation. See
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).

Protocol 16.1 adds an optional notification presentation hint to delivered
messages. It changes model-facing metadata only. Readers retain full presentation
when the hint is absent; older readers ignore it. Proto/client SDK 0.17.0 exposes
the typed hint while existing 16.x peers remain compatible. Publication and
activation are separate.
See [SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Protocol 16.0 adds optional canonical main membership/replay identity,
UI-only main demand and unavailable-runtime notification, and typed peer review
source, approval, and accepted-for-review disposition. The matching
`dpc-tau-proto` and `dpc-tau-client` SDK release is 0.16.0; consumers must update
both pins and rebuild against this protocol. The review path rejects incompatible
senders rather than returning a false worker-delivery ACK.

Protocol 15.0 added `MessagePhase::PartialAnswer` and
`ProviderStopReason::Continue`. `PartialAnswer` preserves the answer phase; only
`Continue` requests sampling in the same outer turn. Rebuild configured extensions
and UI peers together. New readers accept older journals, but old readers cannot
decode the new enum values; journal framing is unchanged and there is no downgrade
migration. See the Codex provider architecture for the bounded continuation contract.

Protocol 14.0 introduces typed prepared-image references and captured image-storage
policy. Inline remains the DTO default; the harness selects Blob only for
durable persistent image invocations with scoped authority. References identify
the exact prepared bytes, not original image recipes;
generic projections strip fetchable keys as well as inline bytes. See
[SPEC-typed-image-tool-results](../../../specs/SPEC-typed-image-tool-results.md).

Protocol 13.1 adds bounded UI-only artifact discovery DTOs. Exact-session UIs
gate discovery/read export on the admitted revision; configured extensions keep
known-key operations without listing. No journal event is added. See
[SPEC-shared-blobs](../../../specs/SPEC-shared-blobs.md).

Generic transient activity request/result DTOs carry opaque operation IDs and
authenticated incarnation ownership, without tool- or shell-specific state.
They govern [SPEC-extension-activity-leases](../../../specs/SPEC-extension-activity-leases.md).

Protocol 13.0 adds authenticated publisher delivery metadata, custom privacy
scope, and generic passive append DTOs. Live first-party shell events are retired;
legacy journal decoding remains. Configured peers must rebuild together, and
older binaries cannot read new passive-append journal variants.

Protocol 12.0 adds typed unusable-local-summary failure authority and bounded
strict-prefix successors. Compatible configured peers must rebuild together;
older journals retain their existing generic failure meaning. See
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md).

Protocol 11.1 adds optional UI-only original discovery paths to AGENTS file
declarations and initialization summaries. Omission falls back to the resolved
file path; identity, deduplication, and model-visible instructions are unchanged.

Protocol 11.0 adds typed exhausted-pre-output transient compaction failure
authority to provider terminals and durable standalone failures. Configured
peers require compatible rebuilds; historical unclassified failures retain
explicit-only recovery. See
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md).

Protocol 10.4 adds exact-session local CLI messaging DTOs and optional typed
CLI-origin metadata on received message facts. Their ephemeral reply capabilities
are not sessions or agents; existing extensions can ignore the optional field.
See [SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

Protocol 10.3 carries optional display-only provider error categories in terminal
reports and canonical responses. Older peers omit or ignore them; unknown future
values degrade to unclassified diagnostics. They do not change failure, retry,
recovery, watch, or standalone-compaction authority.

Protocol 10.1 adds optional-to-use, User-scope papercut history read and
conditional archive operations to the existing extension-data request/reply
contract. Configure optionally advertises the harness revision so a newer
extension can reject these operations locally without disconnecting when an
older harness lacks them. See
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md).

Protocol 10.0 adds per-agent workdir discovery refresh and installed
acknowledgements. Configured extensions require compatible rebuilds: an older
harness cannot acknowledge the shell's committed setter. UI and cooperative
peer skew exceptions remain unchanged.

Protocol 9.0 adds private configured-message-bridge receiver resolution.
It is a directed request/result, not a roster grant, input delivery or journal
event. Older harnesses cannot answer it; configured peers require compatible
rebuilds. See [SPEC-bridge-receiver-designation](../../../specs/SPEC-bridge-receiver-designation.md).

Protocol 8.1 extends existing directed Artifact RPC admission to upload-only
authenticated UIs, gated by the existing SessionAccepted revision. Initial
stdio and attached socket UI transports keep their existing handshake and
lifecycle; no new event or journal payload is introduced.

Protocol 8.0 gives provider terminal reports a distinct DTO from canonical
responses. Only the canonical DTO carries required harness-authored final-status
authority; old canonical records without it are rejected, not defaulted or
migrated. The explicitly chosen major boundary requires configured extensions to
update together, while provider observations retain their prior wire shape.
See [SPEC-provider-execution-reports-and-canonical-facts](../../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).

Protocol 7.5 includes provider-hosted definitions in the shared prewarm/refresh
request. Missing definitions mean an empty list; exact hosted-prefix maintenance
requires peers that preserve this field through lowering. See
[SPEC-provider-cache-refresh-lifecycle](../../../specs/SPEC-provider-cache-refresh-lifecycle.md).

Protocol 7.4 carries optional backend-neutral compaction current/total counts in
the existing transient update. Omission preserves generic activity; the counts
confer no completion authority and never become durable replacement metadata.

Protocol 7.3 carries optional sampled role/group visibility and malformed-header
diagnostics through existing discovery declarations and effective projections.
Omitted policy is unrestricted; old peers may ignore the metadata.
The current agent initialization projection includes all frozen eligible skills
separately from its advertised list. An older omitted eligible set gives empty
selected-agent completion rather than exposing session inventory.

Protocol 7.2 adds transient loaded-agent effort selection and an optional
create-time effort override. Both are runtime-only UI controls; they do not
change durable agent identity or journal replay.

Protocol 7.1 adds optional inter-session sender notices to the message/auth RPC
and optional typed sender/recipient notice snapshots to directional durable
message facts. Missing fields preserve prior behavior, so best-effort
cross-harness mixed versions can degrade by omitting the notice while retaining
message delivery. Each notice is bounded to 64 KiB UTF-8. The contracts are
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md)
and [SPEC-agent-message-delivery](../../../specs/SPEC-agent-message-delivery.md).

Protocol 7.0 added the optional typed sender-trust qualification to external
message parties. Protocol 7.x rejects a configured 6.x extension, although an
older harness could ignore the optional field and continue in a workable
degraded state. Under the current revision
policy, omission of an additive optional field alone does not require a new
major revision. The contracts are
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md)
and
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).

Protocol 6.0 adds directed, non-event Artifact request/result transfers for
shared original bytes. Major-skew admission prevents configured peers from
silently expecting an RPC that an older harness cannot answer. The contract is
[SPEC-shared-blobs](../../../specs/SPEC-shared-blobs.md).

Protocol 5.0 requires complete standalone-compaction boundary and
inference-checkpoint ownership plus an explicit start trigger. Old automatic
threshold, successful-pass continuation, and preflight
predecessor-correlation payloads fail decoding rather than receiving migration,
guessing, or reclassification. The revision remains 5.0 because these canonical
facts are harness-authored, peers cannot publish them, and matched current 5.0
sidecars decode every form the harness emits. This does not make arbitrary old
5.0 payloads or journals compatible.

Protocol 5.0 removes the obsolete `tool.delegate_progress` event schema.
Major-skew admission rejects 4.x peers before they can send a formerly valid
event to a decoder that no longer accepts it. Harness and peer integration must
therefore coordinate rebuilds or updates before activation.

Protocol 4.2 adds opt-in declaration inspection without changing ordinary
startup. Hello's additive support field gates an explicit Configure purpose;
runtime remains the omitted default. The terminal `inspection_complete` message
contains typed declarations and completeness codes, never runtime Ready.
See [SPEC-extension-declaration-inspection](../../../specs/SPEC-extension-declaration-inspection.md).

UI lifetime controls are directed messages, not events: `ui_quit_request` carries
ordinary quit versus explicit daemon-lifetime detach intent, and
`ui_quit_result` reports the harness's committed disposition. The directed
`ui_quit_disposition_changed` projection supplies each participating UI's current
ordinary-quit presentation state, while execution recomputes it atomically.
Unconditional shutdown retains `ui_shutdown_request`. Protocol major revision 3
rejects older UIs before an unsolicited quit-state projection could reach a
decoder that does not recognize it.
See [SPEC-tau-cli-command-mode](../../tau-cli/specs/SPEC-tau-cli-command-mode.md).

Protocol revision `4.0` adds typed local-summary continuation steps and the
durable output-length successor trigger. Major-skew admission rejects all older
extensions and UI clients: silently ignoring the request field would redraft
instead of continuing, and older event consumers cannot decode the new trigger.
The harness and all peers require compatible rebuilds or updates.

Protocol revision `4.1` adds the directed `ui_retry_extension_request` control
and an optional harness revision in the existing UI-only `SessionAccepted`
acknowledgement. A 4.1 UI sends the new control only after a harness advertises
4.1 or newer; absence identifies a 4.0 harness and produces a local upgrade
diagnostic instead of an undecodable request. Older UIs ignore the additive
acknowledgement field, while extension traffic remains unchanged.

`SessionId` and `AgentPromptId` are controlled wire and journal identifiers.
Both accept 1 through 128 bytes containing only ASCII letters, digits, `_`, and
`-`. Construction and deserialization validate that grammar; invalid protocol
or historical journal values fail closed rather than receiving a compatibility
or sanitization path.
`WorkStatusSnapshot`, promoted from `SessionAgentWorkStatus`, owns the canonical
phase/title pair used by agent listings, self-information, and watch notifications.
`AgentWatchWorkStatusNotification` embeds the snapshot under `work_status`, separate
from subscription, epoch, and initial-delivery metadata. Snapshot construction and
protocol and journal decoding reject noncanonical values with bounded diagnostics.
Model reports normalize their title and accept only reportable phases; retained
snapshots also permit runtime-authored unreported and unknown states.

The protocol now separates transient `message.*_reported` inputs from
harness-authored canonical `message.*` facts, carries declared
orthogonal `PeerCapability::MessageBridge` and
`PeerCapability::ActionProvider` authority in `Hello`, and separates transient
provider `provider.models_declared` inputs from harness-authored canonical
`provider.models_updated` current state. The generic authenticated publisher
delivery envelope and the remaining exact event-family mappings required by
[SPEC-peer-event-publication](../../../specs/SPEC-peer-event-publication.md)
remain to be implemented.

Configured extensions request user-visible diagnostics with the dedicated
`extension_notice_request` input message carrying only `message` and `level`.
The request is not an event and cannot set publication metadata; the harness
creates the resulting live-only diagnostic `harness.notice`. See
[SPEC-extension-notice-requests](../../../specs/SPEC-extension-notice-requests.md).

Tool lifecycle uses distinct transient peer declarations
(`tool.registration_declared`, `tool.unregistration_declared`) and protected
harness-authored canonical state (`tool.register`, `tool.unregister`). Canonical
payloads identify the configured extension and its harness-assigned logical
instance; this is stable across supervised process respawn rather than a
process-connection generation. See
[SPEC-tool-declarations-and-canonical-state](../../../specs/SPEC-tool-declarations-and-canonical-state.md).
Configured Provider publishers are limited to scoped tool registration and
withdrawal of their own declarations, with no generic registration or shell
authority. Scope remains mandatory after interception.
`extension.prompt_fragment_publish` remains the extension-authored declaration
name but now defaults to transient and never enters semantic history. See
[SPEC-prompt-fragment-declarations-and-projection](../../../specs/SPEC-prompt-fragment-declarations-and-projection.md).
Per-agent context registration, values, and readiness retain their existing wire
names, default to transient, and remain runtime-only observations. See
[SPEC-per-agent-context-declarations-and-readiness](../../../specs/SPEC-per-agent-context-declarations-and-readiness.md).
Tool progress likewise separates transient Tool/Core/Provider
`tool.progress_reported` observations from protected harness-authored canonical
`tool.progress` facts. Both share the `ToolProgress` payload, but the event names
distinguish a committed peer report from the canonical harness fact. The
enclosing `HarnessInputMessage::Emit` is the peer's private submission message;
see
[SPEC-tool-progress-reports-and-canonical-facts](../../../specs/SPEC-tool-progress-reports-and-canonical-facts.md).
Terminal tool outcomes likewise use transient peer
`tool.result_reported`, `tool.error_reported`, and
`tool.cancelled_reported` inputs, distinct from protected harness-authored
canonical terminal and provider projections. Reports and canonical facts reuse
the existing full terminal payload DTOs. Until the harness selects a view,
`ToolOutput` carries report-only aggregate text and optional split shell capture.
Provider progress and terminal reports
are accepted only for its own routed ordinary calls under the same captured
generation checks. Successful UI display events instead
use dedicated payload-free DTOs, so `tool.result_display` and
`tool.background_result_display` cannot expose raw result data. Event names
establish authorship and commit stage. See
[SPEC-terminal-tool-reports-and-canonical-outcomes](../../../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md).
The old first-party user-shell DTOs remain readable only for historical replay;
live shell protocol codecs belong to `tau-shell-interaction`, outside the
generic event enum. `EventDelivery.publisher` carries authenticated origin
metadata independent of opaque payloads, and custom events may carry generic
agent privacy scope. Passive transcript insertion uses a separate generic
request/fact/result API. See
[SPEC-extension-owned-shell-interaction](../../../specs/SPEC-extension-owned-shell-interaction.md)
and [SPEC-passive-extension-context](../../../specs/SPEC-passive-extension-context.md).
The unchanged `tool.request` name is a peer routing intent from configured
Provider/Tool/Core extensions. Its enclosing `Emit.persist` selects live-only
(`false`) or session-restore (`true`) publication; durable replay carries stable configured
publisher provenance but never requests execution. See
[SPEC-tool-requests-and-routing](../../../specs/SPEC-tool-requests-and-routing.md).
[SPEC-peer-event-publication](../../../specs/SPEC-peer-event-publication.md)
governs publication metadata and persistence classification.

For changes to protocol-facing event persistence or the harness-extension
interface, follow the approval requirements in
[GATE-persistence-and-extension-interface-change-approval](../../../specs/GATE-persistence-and-extension-interface-change-approval.md).

The shared Hello advertises the explicit protocol revision governed by
[SPEC-extension-protocol-versioning](../../../specs/SPEC-extension-protocol-versioning.md).
The revision covers this wire contract and extension-visible event behavior, not
Cargo releases or journal physical formats.

Saved-agent operator unload uses dedicated `UnloadSessionAgent` and
`UnloadSessionAgentResult` control messages. They are directed and transient,
not generic events; the only extension-visible or durable semantic transition
remains `session.agent_unloaded`. The inverse `LoadSessionAgent` and
`LoadSessionAgentResult` follow the same transport rules and use the existing
`session.agent_loaded` fact.

Detailed turn activity is a required transient field in complete
`agent.stats_updated` snapshots and an optional field in live roster entries.
Tool declarations classify active calls through the reserved
`tau:turn:manipulator`, `tau:turn:data_fetch`, and `tau:turn:wait` tags.
Configured Tool/Core extensions may replace their bounded, transient
per-agent `agent.runtime_indicators_declared` contribution; the only current
indicator is `timer_scheduled`.

Prompt lifecycle deliberately separates the durable, content-free
`agent.prompt_started` authority fact from the transient, content-bearing
`agent.prompt_created` provider request. Their ordering, replay, and compatibility
contract is governed by
[SPEC-provider-prompt-materialization-authority](../../../specs/SPEC-provider-prompt-materialization-authority.md).

Transient `extension.internal_prompt_submit_request` carries optional
`internal_prompt` or `timer` activation provenance. Absence preserves ordinary
internal-prompt behavior. The field adds no publisher authority; the harness
copies only the classification into its content-free queued-activation fact.
See
[SPEC-internal-prompt-submit-requests](../../../specs/SPEC-internal-prompt-submit-requests.md).

Bounded provider quota reports are transient provider observations.

Provider execution separates transient Provider-authored `_reported` observations
from harness-canonical facts and the directed UI retry outcome. Finite failure
reports supply response-local evidence; only canonical `ProviderAttemptFailed`
can carry a durable retry obligation and reserved successor.
The optional Hello admission capability adds content-free Prepare, Prepared and
Ready stages, followed by single-use Execute or Release. Execute carries the
fresh full prompt; no full prompt crosses preparation or waits in retry state.
See [SPEC-provider-attempt-retries](../../../specs/SPEC-provider-attempt-retries.md)
and
[SPEC-provider-execution-reports-and-canonical-facts](../../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).
Canonical standalone execution accounting is a separate durable fact. Its
required session id selects the live and restored ledger; prompt and logical
attempt form its idempotency key. Usage is a closed known-or-unknown value and
accepted-or-rejected output disposition remains independent from billing.
The harness accounts for each correlated standalone finite failure or terminal
without a lifetime 64-attempt ceiling. Distinct prompt IDs identify successors
within the same transaction. Duplicates add nothing; provider counters cannot
authorize backfill or change the harness-owned ordinal. The last
representable `u32` identity is terminal-only.
A cancellation-time initial observation can be marked awaiting;
one separate final correction event may then fill its absent usage/backend/cost
without creating another logical attempt.

Cache-refresh lifecycle adds directed sensitive harness requests plus a
content-free Provider terminal report/canonical fact. Its nonpersistence,
routing, deadline, and correlation contract is
[SPEC-provider-cache-refresh-lifecycle](../../../specs/SPEC-provider-cache-refresh-lifecycle.md).

`provider.quota_replace_reported`, `provider.quota_patch_reported`, and
`provider.quota_clear_reported` carry opaque profile epochs, strict sequences,
complete stable-key window records with independent usage/timing clocks, and
exact `ModelId` route bindings. Only the harness publishes protected
`harness.provider_quota_changed` full current snapshots after downstream
validation. None of these events are semantic transcript history. The trust and
pacing contract is
[SPEC-provider-quota-pacing](../../../specs/SPEC-provider-quota-pacing.md).

`tau-proto` owns Tau's shared wire data transfer objects and codec helpers. Treat every public type here as protocol surface unless it is explicitly private to tests.
`OpaqueProviderItem` owns one canonical pair of structured provider value and
required raw JSON. Construction and deserialization validate semantic equality,
and the enclosing `ContextItem` codec validates that the raw provider `type`
matches its reasoning, compaction, or unknown-item variant. Invalid and old
raw-less records fail closed; the protocol provides no synthesis or migration
path.
`AgentId` wire decoding, serialization, durable parsing, equality, and display
use only the canonical unsigiled identifier. User-input parsers may call the
separate reference parser, which removes exactly one optional leading `@`
before applying the canonical grammar; it does not widen accepted wire or
stored values.

Agent lifecycle includes the content-free
`agent.user_interaction_recorded` durable fact. Its persisted-record timestamp
represents acceptance of a visible UI interaction without duplicating prompt
text. The summary projection contract is
[ARCH-tau-core](../../tau-core/specs/ARCH-tau-core.md).

Durable `agent.prompt_submitted` and `agent.prompt_steered` facts carry an
optional `InternalPromptKind`. `context_size_alert` marks the existing fact at
which that harness-owned alert reaches model context; it has specialized
presentation. `background_tool_completion` identifies the harness lifecycle
prompt for a completed background tool so human UIs can suppress it without
classifying prompt prose. Current completion prompts carry payload-free control
notices rather than `tau_background_result` previews. That registered envelope
remains recognizable in historical context. Ordered source text instead uses
`tool_output`; typed waits carry successful completion receipts with no
source body. The receipt `outcome` distinguishes `completed`, `error`, and
`cancelled`. See
[SPEC-streamed-tool-output](../../../specs/SPEC-streamed-tool-output.md).
The contracts are
[SPEC-compaction-and-context-recovery](../../../specs/SPEC-compaction-and-context-recovery.md)
and
[SPEC-context-output-formatting](../../tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
Both prompt facts also carry required harness-stamped
`PromptSubmissionSource` provenance while retaining raw accepted prompt text.
They separately carry validated `trusted_internal_spans`; only those durable
ranges authorize `<tau_internal>` provider projection, while absent spans and
delimiter-shaped text remain ordinary payload. Core, harness, and CLI use the
source for routing and source-aware presentation: authenticated extension
prompts are attributed while typed HarnessInternal prompts use the diagnostic
setting. Protocol CBOR, durable authority, and UI consumers retain raw accepted
text. See
[SPEC-interactive-user-prompt-envelope](../../../specs/SPEC-interactive-user-prompt-envelope.md).

Durable tool terminals and transcript `ToolResultItem`s carry serde-defaulted
`ToolResultPresentation`. `tool_payload` is the extension-submitted default;
the harness alone stamps `harness_dedup_pointer`, including when retaining
terminal results through replay or compaction. `ToolCancelled` carries the same
presentation field and an optional complete-replacement `ToolUseState` display,
so cancellation can retain tool-owned generic presentation through canonical
publication and replay.

Protocol version 0 requires an extension's first harness response after
`Hello` to be `Configure`. Its optional validated `ToolNamePrefix` establishes
the connection's immutable structural name scope as specified by
[SPEC-extension-tool-prefixes](../../../specs/SPEC-extension-tool-prefixes.md).
The configured extension instance name is required and supplies the stable
harness-stamped publisher ID for canonical `message.*` facts derived
downstream from extension-published `message.*_reported` events.
Their wire and validation contract is
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md).
The same configured instance identity appears as `publisher_extension_id` in
harness-authored `provider.models_updated` snapshots derived downstream from
provider `provider.models_declared` events.
The protocol has no extension user-message prompt request; the only extension prompt
request is the narrow `extension.internal_prompt_submit_request` control path
with `agent_id`, `text`, optional `ctx_id`, and optional typed `activation_kind`
(`internal_prompt` or `timer`). It defaults to `persist=false`; its
commit-before-effects contract is
[SPEC-internal-prompt-submit-requests](../../../specs/SPEC-internal-prompt-submit-requests.md).
`agent.start_request`, `agent.start_accepted`, and `agent.start_failed` are
`persist=false`-by-default startup protocol events. Acceptance carries fixed-size
operation correlation and becomes requester-visible only after canonical commit;
the compact failure is the shared post-accept terminal, with
`agent.start_result` retained as its directed projection. See
[SPEC-start-agent-requests](../../../specs/SPEC-start-agent-requests.md).
UI agent creation similarly carries a caller correlation id and receives one
transient requester-directed admission result. Its distinct prompt correlation
binds later transient pre-materialization failures and the provider prompt chain;
create admission does not claim prompt execution success. See
[SPEC-ui-create-agent-admission](../../../specs/SPEC-ui-create-agent-admission.md).
The protocol deliberately provides no generic transport registration, ingress
acknowledgement, reply-route, deduplication, or send-completion schema.
Streaming readers reject a single encoded protocol message larger than 32 MiB
before higher-level connection or activation queues receive it.

Provider debug captures use the dedicated `provider_debug_capture` input
message, not `Emit`. The message carries typed session attribution and a closed
`Prompt(AgentPromptId)` or `CacheOperation(Id128)` attribution,
capture class, and opaque zstd bytes. It is non-journaled, debug-redacted, and
accepted only from an authenticated configured Provider; the harness owns path
selection and never parses or decompresses the payload.
The closed `cache_diagnostic` capture class adds only private scalar observations
under this same opaque, best-effort transport. It creates no event, journal or
canonical accounting fields.
The closed `provider_attempt_timing` class similarly carries one bounded scalar
record per eligible finite attempt. The provider owns its schema and metric
definitions; the harness still treats the compressed body as opaque and supplies
only authenticated attribution, path selection, admission, and retention.
The prompt-only `codex_reported_timing` class uses the same opaque transport for
response-associated provider scalars, separate from local attempt timing records.
Operation attribution is allowed only for `cache_diagnostic`, not exact/raw
classes. Its strictly validated lowercase-hex identity is private and has no
prompt, routing or terminal authority; generic Debug redacts it.

Provider-visible images are transport-neutral binary values attached to tool
results, separate from message authorship. CBOR is the durable/IPC byte
transport; provider-specific data URLs are never protocol truth. Debug
representations summarize byte length rather than formatting image bytes.

## Directional messages and CBOR

Harness input and output messages are directionally typed. Keep request/response
envelopes in the correct enum. The internal protocol compatibility policy is
[GATE-no-backward-compatibility](../../../specs/GATE-no-backward-compatibility.md).

Message facts keep stable publisher-domain party and conversation identities
separate from optional mutable display presentation. Provider presentation
uses the opaque references and optional typed metadata specified by
[SPEC-external-message-reports-and-facts](../../../specs/SPEC-external-message-reports-and-facts.md),
and carries the harness-stamped publisher separately.
Shared visible escaping covers controls, bidi/zero-width/default-ignorable
structure, variation selectors, Hangul fillers, and noncharacters so UIs and
provider XML never interpret hostile metadata.

`encode_message` writes one self-delimiting CBOR item. `decode_message_from_slice` and the harness input/output slice helpers must decode exactly one item and reject trailing bytes; use `MessageReader` for streams of concatenated messages.

Extension data includes the configured-instance `Secret` scope and complete-file
generation compare-and-swap governed by
[SPEC-extension-secret-storage](../../../specs/SPEC-extension-secret-storage.md).
`ExtensionDataRequest.expected_session_id` optionally carries the request-level
Session-scope target; absence preserves older wire producers and lets the harness
substitute frame-admission identity. The typed `SessionMismatch` result reports a
target that is no longer current.
Secret request and result debug projections expose lengths and operation metadata,
never payload bytes.

Remote discovery, consent, assignment and ordinary inter-session messages
require protocol 29.53 or later at both ends. Both harnesses check the same
direction, independently of direct or connected routing. Connected sends
also need matching live connection decisions. The dedicated submission and callback carry the
original message or authentication request and its pin. Sender and recipient
session IDs stay separate from agent IDs. The receiving session selects its own
recipient under its current routing policy. Tau rejects raw ordinary
submissions and callbacks. A successful result names the actual local recipient.
A historical review disposition means main retained the message for review; it
does not report delivery to the original worker. A failure reports a bounded
classification.

`peer_session_probe` carries discovery requests and exact one-shot callbacks
for discovery and selection. The result distinguishes incomplete probes from
a negative answer. Discovery alone grants no permission to send.

`get_current_session` is a local-control, requester-directed RPC that returns the
harness's in-memory current session id and immutable canonical startup project
root. Runtime discovery uses both fields to establish live identity without
trusting adjacent metadata. See
[SPEC-tau-proto-session-events](SPEC-tau-proto-session-events.md).

Every UI or External client routed through the shared runtime namespace binds
`Hello.expected_session_id` to its exact target. The harness admits the
connection only when that value equals its immutable bound session and replies
with `session_accepted` before later semantic traffic. Configured extensions on
private transports retain their existing non-runtime handshake. A missing or
mismatched runtime target receives a disconnect.

`get_session_agent_list` is a separate UI-only, requester-directed RPC for the
harness's exact current session. Its bounded result contains membership
lifecycle, persistence, runtime/navigation classification for live rows, and
content-minimized creation labels. Live rows also carry their current canonical
work-status phase/title snapshot. It is not an event and has no
extension/external request path.

Session discovery uses transient session-provider registration, complete atomic
session/agent source snapshots, and correlated readiness. `session.agent_loaded`,
per-agent snapshots, keyed context, readiness, the durable initialization
replacement, and the canonical agent projection carry a mandatory
`AgentInitializationId`. The harness alone authors the durable replacement and
canonical projections. Their contract is
[SPEC-session-discovery-declarations-and-readiness](../../../specs/SPEC-session-discovery-declarations-and-readiness.md).
Per-agent provider registration, keyed context publication, and readiness remain
transient and use the same exact initialization correlation. Their contract is
[SPEC-per-agent-context-declarations-and-readiness](../../../specs/SPEC-per-agent-context-declarations-and-readiness.md).

`term.osc1337_set_user_var` and `term.bell` retain their existing DTOs, wire
names, and caller-selected Emit metadata. The harness excludes both from semantic
stores, and terminal consumers act only on live delivery. See
[SPEC-terminal-output-side-effect-events](../../../specs/SPEC-terminal-output-side-effect-events.md).

`extension.event` carries an extension-owned nested event name, optional session
metadata, and opaque CBOR. Reserved first-party categories remain structurally
unrepresentable. Custom events are live subscriber traffic rather than semantic
history; authenticated publisher identity is not yet present on wire delivery.
See [SPEC-custom-extension-events](../../../specs/SPEC-custom-extension-events.md).

`ui.prompt_draft` and `ui.focus_changed` retain their typed payloads and transient
event defaults. Caller-selected Emit metadata remains separate: the interactive
CLI currently sends both with `persist=true`, while the harness excludes both
from semantic stores for either value. See
[SPEC-ui-prompt-draft-and-focus-events](../../../specs/SPEC-ui-prompt-draft-and-focus-events.md).

`agent.metadata_set_request` and `agent.metadata_unset_request` reuse the
canonical metadata payload shapes but are distinct `persist=false`-by-default peer
requests. Only harness-authored `agent.metadata_set` and
`agent.metadata_unset` are durable facts. See
[SPEC-agent-metadata-requests-and-canonical-facts](../../../specs/SPEC-agent-metadata-requests-and-canonical-facts.md).

`ui_debug_event_stats_request` is a flat peer-to-harness message rather than a
bus event. Its payload selects one configured extension by name; authorization
and the directed notice response remain harness concerns.
`ui_shutdown_request` is a flat payload-free peer-to-harness message; its
authorized effect is unconditional canonical harness shutdown rather than
event publication.
`ui_tree_request` is a flat message carrying the session and optional target
agent; the harness returns its rendered tree only to the requesting UI as one
live-only response notice. `ui.navigate_tree` remains a distinct state-changing event.

`agent.stats_updated` remains a transient complete runtime snapshot. Its
`estimated_api_cost` is self-only; its defaulted
`creator_subtree_estimated_api_cost` is the inclusive current-harness
authenticated-agent-creator total. Neither total becomes a journal fact.
Ordinary estimates reset on restart. On Resume and sequence-continuing
Initial/New, the harness rebuilds the standalone share from authorized,
committed accounting facts and authenticated creator edges for the same
session, including those of unloaded durable members, under
[SPEC-provider-execution-reports-and-canonical-facts](../../../specs/SPEC-provider-execution-reports-and-canonical-facts.md).
New decoders synthesize zero when older payloads omit the defaulted subtree field.
Its optional `inner_turns_total` reports the agent tree's durable count of
ordinary materialized inference prompts. It omits unavailable skewed-peer
evidence rather than claiming zero, and excludes standalone compaction and
transport retries.

Provider-hosted tool capabilities and materialized definitions occupy a
separate namespace from registered Function/Custom tools. Exact-route
capabilities live in `ProviderModelInfo`; transient `AgentPromptCreated`
snapshots the selected hosted definition and never turns it into
`tool.request`. Assistant citation metadata is semantic `MessageItem` content,
while raw Responses sidecars remain provider replay syntax only.

Harness-authored `ToolStarted.invocation_policy` carries hidden restrictions
frozen with an ordinary prompt. It is absent from `ToolRequest`, so models and
configured extensions cannot select or relax it.
