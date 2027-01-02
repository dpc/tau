# Extension SDK releases

## SDK 0.73.0 / skills 0.30.0

Protocol 30.5 adds `incomplete_thinking` to `ProviderAttemptFailedReport`
and `ProviderRetryPlan`. Set it to `false` in existing Rust literals. Only
`Unknown` can carry this refinement. Older peers omit or ignore it, so upgrade
the provider and harness together to enforce the one-retry limit.
Handle `ProviderErrorCategory::IncompleteThinking` in exhaustive matches;
older readers display an unclassified failure.

Protocol 30.4 adds `HarnessRoleDetails.configured_model` for role editors.
Set it to `None` in existing Rust literals. Older harnesses omit the field;
keep checking `model` before displaying effective parameters.

Exact event subscriptions now use the canonical built-in category when you
construct an `EventName` with that category's spelling in `EventCategory::Other`.
Custom categories and wire spellings stay the same, so you don't need to migrate.

Encoding outbound `InternalPromptContent` now fails if an audio attachment is
invalid. The existing `with_audio` helper checks that the audio blob is 1 byte to
8 MiB and that ordinary Data has a nonempty rendered transcript. The wire format
for valid attachments and receiver validation are unchanged.

The Rust SDK removes `ContextVisibility::selector_bytes`. To check whether a
skill catalog fits the admission budget, use `SkillCatalog::check_size`, which
measures the full encoded catalog rather than just selector text. The wire
format is unchanged.

Tool status displays can set `ToolUseState.blobs` to show named blob links
and `blob_output` to distinguish an output from its inputs. Both fields can
be omitted; exhaustive Rust struct literals must initialize them.

Update both harness and client to protocol 30.3 to prevent duplicate execution
after a tool name collision. SDK tool handlers skip observer deliveries
automatically. Raw executors can use `EventDelivery::executable_tool_start()`;
typed live executors must skip `cx.tool_start_observer`. Set the new field to
`false` in existing delivery literals unless simulating an observer.

Treat `agent.runtime_unavailable` as a runtime update, not proof of membership.
It can follow `agent.started` when the first main load fails before
`session.agent_loaded`. The wire format is unchanged.

Protocol 30.2 adds `UiRetryExtensionRequest.restart_running`. Set it to
`false` to keep retrying only exhausted extensions. With a name and `true`,
a supporting harness can also interrupt a running extension.

Protocol 30.1 adds `ui.prompt_accepted`, a direct notice that confirms
admission of a correlated visible UI prompt to an existing agent. UI clients
that need admission confirmation can use this notice. Extensions need no
changes.

## SDK 0.72.0 / skills 0.29.0

We published proto 0.72.0, client 0.72.0, and skills 0.29.0 on crates.io.
The package archives and SDK tags point to source commit
`964a9197fc6b8a713c75cf5b09465d3b2e94dd77`. The registry-only checks passed
on Rust 1.91 for the core SDK and on Rust 1.97 for the mixed client, proto,
and skills consumer.

Rebuild all configured extensions with protocol 30.0 before switching the
harness. Use proto and client 0.72.0 together and update optional skills to
0.29.0. If upgrading from 0.70.0, also apply the source changes below for
0.71.0. Protocol 30.0 includes the features through 29.65; use capability
checks rather than comparing minor numbers across majors.

The harness rejects 29.x extensions before Configure. Upgrade both harnesses
for inter-session messaging. UI attachment remains best-effort across majors;
upgrade the UI for blob operations.

If you intercept `tool.result_reported` or `tool.error_reported`, expect the
full report, including any `aggregate_body` and `shell_capture`. Return a
complete report when replacing it. The harness selects the view for ordinary
subscribers after interception.

If you send metadata sets with a mutation id, handle
`HarnessOutputMessage::AgentMetadataSetRejected` in your receive loop. If you
use the SDK runner, register a handler with `ExtensionBuilder::on_output_message`.
Match the agent, key, and mutation id to the original request. Surface the
error without automatically retrying the rejected write. Keep using live
canonical facts for successful writes and keep your existing handling for
uncertain outcomes.

Use `BlobOp::Open { key }` and remove `report_missing` from your calls.
`Open` returns `BlobError::NotFound` only after it confirms the blob is absent.
It still reports integrity, permission, and I/O failures separately. `Stat`
behaves as before.

By default, protocol 30 refuses to open journals marked 29.x and leaves them
intact. Use the [opt-in startup reset](session-startup.md#opt-in-reset-after-protocol-upgrades)
only if you intend to discard the selected session.

## SDK 0.71.0 / skills 0.28.0 (source only)

Protocol 29.65 adds `recall_intent` to `UiRecallQueuedPrompt` and
`AgentPromptRecalled`, and `recalled` to `AgentPromptFailed`. Use `None`
and `false` for unrelated traffic. Older peers may omit these fields.

Protocol 29.64 adds `LoadSessionAgent` and `LoadSessionAgentResult` for
attached UIs. Update exhaustive message matches; extensions keep receiving
the usual membership and replay events.

Protocol 29.63 adds optional `EventDelivery.agent_observation`. Set it to
`None` in synthetic deliveries or use the existing constructors.

This SDK also covers protocol 29.61 and 29.62. Protocol 29.61 adds optional
schema validation for local CLI replies. Set `CliMessageRequest.response_schema`
to `None` for ordinary messages. If you request validation, handle a terminal
`CliMessageResult::ResponseFailed` after delivery. With protocol 29.62 or newer
on both the client and the harness, also handle nonterminal
`CliMessageResult::CorrectionRequested` notices. Configured extensions need
no protocol changes.

## SDK 0.70.0 / skills 0.27.0

Protocol 29.60 adds optional audio to extension Data prompts. Update exhaustive
Rust matches on `InternalPromptContent` to cover `DataWithAudio` and
`CapturedTurnWithAudio`. Publish proto first: client and skills require
exactly proto 0.70.0.

Use `ClientHandle::submit_data_with_audio_detached` or
`ClientHandle::submit_captured_turn_with_audio_detached` with
`Configure.harness_protocol_version` and one `AudioReference` containing
the original upload descriptor, including its identity and size. On older or
unknown hosts, the client uses the existing transcript fallback without audio.
Each helper enqueues once. If the outcome is uncertain, do not resend. Opting
in lets compatible providers receive the entire file, including metadata, even
when Tau replays history after a model switch. See
[internal prompts](../specs/SPEC-internal-prompt-submit-requests.md#transcript-audio).

## SDK 0.69.0 / skills 0.26.0

This release pairs proto and client 0.69.0 with the optional skills
package 0.26.0. The SDK advertises protocol 29.59 and includes the changes from
29.57 through 29.59.

Protocol 29.59 adds `AgentStandaloneCompactionFailed.error_category`, an optional
display-only field. Initialize it to `None` in Rust literals and handle the new
`ProviderErrorCategory` variants `InvalidPrompt` and `PromptFlagged` in exhaustive
matches. Older clients ignore the field and decode unrecognized categories as
`Unknown`. Retry and recovery behavior stay the same.

Protocol 29.58 adds the optional `ToolInvocationPolicy.standalone_search` field.
Initialize it to `None` in exhaustive Rust literals. Older subscribers ignore
the field. The built-in provider needs this prompt binding to run standalone
search.

Protocol 29.57 adds `Sockets::listen_capability` and `Sockets::attach_capability`.
Update exhaustive matches on `socket::Op`, `Notice`, and `Failure`. On older hosts,
both SDK runtimes return `Unsupported` for capability setup. Named socket APIs
still work on 29.32 and later. See
[live sockets](sharing.md#live-socket-capabilities).

## SDK 0.68.0 and earlier

With protocol 29.56 (proto/client 0.68.0, skills 0.25.0), a message bridge
can register one hidden function with both `DIRECT_MESSAGE_BACKING_TOOL_TAG`
and `ROUTE_BACKING_ONLY_TOOL_TAG`. Check `ToolNameScope::harness_protocol_version`
and `ProtocolVersion::supports_direct_message_backing` before using both tags.
Keep the standalone registration on older or unknown hosts. The hidden
function receives the public `message` arguments unchanged, including
`recipient_id`. Before sending, the bridge must check the instance,
destination, actor, and policy.

In Rust literals, initialize `MessageDelivered.read_only` to `false`. Set it
only on supported hosts for confirmed receive-only destinations. Like
`connection_id`, it provides display advice that the harness freezes at first
acceptance.

Protocol 29.56 adds `MessageDelivered.message_options`. Use `Vec::new()` in
Rust literals. The harness discards report values and supplies its own
display-only snapshot. When comparing a canonical echo with a submitted report,
copy the names from the echo into the expected fact. Older readers ignore the field.

Protocol 29.55 lets bridges add `tau:route-backing-only` to `ToolSpec.tags`
to keep a `RouteAction.backing` grant without exposing a standalone tool.
Use a public name other than `web_search` or `web_fetch`, and only set the
tag on a 29.55+ harness. Older harnesses treat it as an ordinary
policy tag and still expose the tool.

Protocol 29.54 adds the optional `tools:scheme-exec-grammar` model tag.
Advertise this tag only if you consume the harness's Boolean
`x-tau-scheme-exec` annotation on the Scheme `exec.code` schema before
sending tools upstream. Mixed versions can continue without the experimental
decoding hint if you omit `compat.scheme_exec_grammar`. Older built-in
providers reject this key.

Protocol 29.53 adds `PeerSessionProbe.origin` and `PeerConsentProbe.directions`.
Use `None` for legacy Rust literals and `false` for the new
`PeerSessionProbeResult.incomplete` flag. Both harnesses must upgrade to exchange
peer messages or metadata. These fields do not affect journal replay.

Protocol 29.52 adds `ToolResultContentPart::Audio` and `AudioReference`.
Update exhaustive matches and use `is_media_reference` and
`encoded_media_bytes` for both images and audio. Keep audio bytes and
prepared keys out of logs. Providers that support native audio in paired
and background outputs can advertise `tools:audio-results`. Older peers
receive no audio.

Replace `PcmWav` checks with `audio_mime_type` to recognize WAV, MP3, M4A,
WebM and Ogg. Rebuild the audio readers, harness and providers together.
Tau forwards the original bytes, including metadata.

Protocol 29.51 (proto/client 0.67.0, skills 0.24.0) adds the optional
`ToolUseState.parent_call_id` field. Harness displays can use it to associate
codemode child terminals with their parent. Leave it `None` in tool reports
and Rust literals. Older subscribers ignore the field.


Protocol 29.50 adds the optional `ToolUseState.conversation_text` field for
transcript output from the harness. Set the field to `None` in Rust literals.
Older readers ignore the field. In UIs, render the text from
`tool.result_display` even when tool rows are hidden.

Protocol 29.49 adds `Event::AgentExecFinal`. Update exhaustive matches and
subscribe to `agent.exec_final` alongside `provider.response_finished` to
receive these assistant answers live and on replay. Upgrade the harness and
clients together: older clients miss answers from `agent.exec_final`.

Protocol 29.48 adds the optional `response_schema` field to `UiCreateAgent`,
`UiPromptSubmitted`, and `AgentPromptCreated`. Set it to `None` in ordinary
Rust literals. Older readers can ignore the transient hint. Callers still
need to check the answer.

Protocol 29.47 adds `full_tool_call_displays` to `ProviderResponseFinished`.
Use an empty vector for the field in ordinary Rust literals. The harness fills
it in for invocation diagnostics in full-tool UI mode. Provider reports stay
unchanged. The field is optional on the wire, and older readers ignore it.
With protocol 29.46, initialize `MessageItem.provider_content` and
`ToolBackgroundResult.provider_content` to an empty vector in Rust literals.
Only the harness originates background images. Older peers see the text.

With protocol 29.45, you can raise the machine capture budget to 1 MiB for
an `exec` child when `ToolStarted.parent_call_id` is present. For shell process
reports, use `.body(ordered_preview).stream_tail(unreported_text).shell_capture(streams)`.
Keep the existing capture policy for direct calls. Upgrade the harness and
extensions together. Older harnesses can lose split streams or reject larger
results. Older producers omit the split fields.

With protocol 29.44, return the same result and error details regardless of
call mode. The harness selects the terminal view before interception. Use
`ToolOutput::body` for complete text and `data` for an independent machine
value. When streaming text, use `.body(bounded_capture).stream_tail(unreported_text)`.
For older or unknown harness versions, use `ToolReportView::for_legacy_call`
and `select_event` before sending the report. See
[terminal views](../specs/SPEC-terminal-tool-reports-and-canonical-outcomes.md#terminal-views).

With protocol 29.43 on both sides, the harness derives an `exec` signature
from `parameters` when you register an ordinary extension function without
a usable one-line `exec_signature` override. Supply an override to describe
result and progress shapes. Before upgrading, tag tools
you want to keep out of `exec` with `tool:direct-only` and omit the override so
older harnesses keep them direct-only too. Older extensions still need
explicit signatures for `exec`.

Protocol 29.42 removes `ReconciliationIntent` from both `Admit` and `Reconcile`.
Check `supports_native_admission()` on the live Configure version before
sending creates or retries with `Admit { resource, occurrence }`. Use
`Reconcile` for lookup only. Upgrade both sides together for [native retries](channel-routing.md#native-create-retries).

Protocol 29.41 adds optional `dispatch_to_first_semantic_us` to
`ProviderResponseFinished`, `ProviderAttemptFailed` and their `Report` types.
Use `None` in Rust literals unless the provider measured the ordinary
inference attempt's [first semantic output](../specs/SPEC-provider-response-streaming.md).
Older wire readers ignore the field.

Protocol 29.40 adds `PeerLaneAuthority::Session` for session defaults.
`PeerLane::actor()` returns `None` for a session rule and `Some` for an exact
actor rule. Older subscribers skip session default changes.

Protocol 29.39 adds optional `peer_address` to `AgentMessageSent` and
`AgentMessageReceived` to record the original peer address. Use `None` in
local Rust literals. Older readers can ignore the field. Use `recipient` on
sends and `recipient_id` on receives to identify who received the message.

Protocol 29.38 introduced `ChannelRouteOperation::Admit` for [native denials](channel-routing.md#route-control-and-fresh-input).
Check `supports_native_admission()` before calling `Admit`. Treat
`ChannelRouteOutcome::Denied` as a terminal policy refusal. On `Reconciled`,
use the usual pinned acceptance flow.

Protocol 29.37 adds the optional `RouteAssignment.current` field. It identifies
the inbound message to hand off to a local worker when assigning a route. Set it
to `None` to route future messages only. Older wire readers ignore it.

On 29.37, keep the `RouteEndpoint` that `SelectFresh` or `Reconcile` returns
when you submit a pinned report. Its optional `route_origin` identifies the
original resource for local forwarding. Set `route_origin` to `None` in
`MessageDelivered` reports and synthetic endpoint literals. Older clients can
still deliver messages. Without the fingerprint, main cannot hand off the
current message.

In 29.36 Rust literals, move `PeerLane.source` into the `Connected` or
`Independent` authority. The wire fields stay flat. Denials need only the
remote actor name, so main can deny even when the peer is offline.

Protocol 29.36 retires the 29.24 peer approval exchange. Use `None` for
`intended_worker` in ordinary `DirectPeerPin` and `PeerMessagePin` literals.
Handle `PeerLaneAuthority::Denied` in exhaustive Rust matches. Both hosts
need 29.36 for [worker delivery to fall back to main](channel-routing.md#connecting-two-known-peers).

Protocol 29.30 adds the optional `AgentMessageReceived.intended_recipient`
field. Set it to `None` in ordinary Rust literals. When peer routing selects
a different recipient, `intended_recipient` records the original addressee
and `recipient_id` identifies who received the message. `peer_address`
preserves how the message was addressed. Older event readers ignore
the new field.

Current hosts no longer create per-message review holds. They accept but
ignore `inter_session.review_direct_messages`. A legacy ACK with
`review_recipient` confirms only that the receiving main accepted the message
for review. It does not confirm delivery to the intended worker. The
`PeerMessageReview` types and events remain available for replaying old
journals and resolving retained holds. See
[historical review holds](agent-messaging.md#historical-review-holds).

Protocol 29.29 (proto/client 0.66.0, skills 0.23.0) addresses native sends
and controls by exact sender resource. Check the live Configure revision
with `supports_sender_resources()`. Include the admitted `source_locator`
on delivery. Omit `reply_handle` and `OutboundDestination.reply` from Rust
literals. Keep one live offer per locator and save its `Offered.handle` so
you can retire it. See [channel routing](channel-routing.md#sending-and-invoking-native-operations).

Protocol 29.28 adds `ToolSpec.exec_signature`. To describe an eligible extension
function in `exec`, set this field to a one-line signature suffix such as
`(*, path: str) -> {kind: str, blob: str}`. The harness supplies the effective
tool name. After `->`, describe the value returned by a successful `wait` call.
Append `; update: <shape>` to describe semantic updates.

The optional `ToolStarted.model_visible_name` carries a display alias. Keep
routing by `tool_name`, and use `None` for the alias in ordinary Rust start
literals.

Protocol 29.27 adds the optional `ToolStarted.parent_call_id` so UIs can mark
live codemode call rows as nested. Set it to `None` in ordinary Rust
start literals. Older wire readers can ignore the field and continue to
handle starts as ordinary calls.

Protocol 29.25 adds optional `accepted_trailer_text` to canonical
`ProviderResponseFinished` events. Use `Vec::new()` in ordinary Rust literals.
Provider reports are unchanged. Older clients see the same transcript prose.

Protocol 29.24 lets a worker request a missing route to an exact peer worker
without sending the attempted message to the peer. Both harnesses must support
29.24. Control frames carry only route identifiers, participants, and disposition.

In exhaustive Rust matches, handle `PeerLaneOperation::RequestMember`,
`HarnessInputMessage::PeerRouteQuery`, `HarnessOutputMessage::PeerRouteResponse`,
`RouteRequestDestination::Peer`, and `RouteRequestReceipt::PeerDecision`.
Existing saved receipts and independent grants remain readable. This change
covers proto and client 0.65.0 and skills 0.22.0.

In `OutboundDestination` literals, set `requestable: false` for private or
reply-bound destinations. To let workers address a proactive `message` offer
by its exact locator, set `requestable: true`. Existing offers on the wire
default to private.

Set `route_request: None` on ordinary `AgentMessageReceived` literals and
`request: None` on independent `RouteAssignment` literals. Tau records the
typed request or decision only on the local agent receipt and ties a
request-scoped assignment to the request ID. Existing saved records need
neither field.

Protocol 29.22 adds support for independent routes to exact workers in this
source SDK.
Set `worker: None` on ordinary `PeerConsentProbe` and `DirectPeerPin` literals.
Peer lane assignment records distinguish connection-backed authority from
independent exact-worker routes.

Protocol 29.21 requires a purpose for each new route assignment and adds a
worker receipt. The receipt was pull-only at first. Current harnesses use ordinary
activation and give each removal receipt a distinct ID. Older assignments without
a recorded purpose remain valid: `RouteAssignment::purpose` is `None`, and the
harness need not send a receipt for those assignments. Construct a `RoutePurpose`
with `TryFrom<String>`.
Exhaustive `AgentMessageKind` matches must handle
`RouteAssignment(notice_id)`. This change is source-only: proto and client
0.65.0, and skills 0.22.0.

Protocol 29.20 support is in the source SDK: client and proto 0.64.0 and
skills 0.21.0.
Exhaustive `HarnessInputMessage` matches must handle `DirectPeerMessage` and
`DirectPeerAuth`. Existing connected peers can still use protocol 29.18.

Client and proto 0.63.0 support protocol 29.19 in source. Configured tools can
opt in to [live conversation handoff](channel-routing.md#live-conversation-handoff).
Set `live_handoff: None` in existing `ToolInvocationPolicy` struct literals.
This change is source-only: it neither publishes the SDK packages nor releases
the application.

Client and proto 0.62.0 and skills 0.19.0 support protocol 29.18,
which adds connected peer messages and authenticated sender lanes. Set
`pinned: None` in existing Rust outbound review literals for legacy records.

Client and proto 0.61.0 and skills 0.18.0 support protocol 29.17,
which adds content-free peer consent probes and local session decisions.
Bridges can use this revision without implementing peer routing.

Client and proto 0.60.0 and skills 0.17.0 support protocol 29.16.
Set `witness: None` in existing `MessageAcceptanceResult` literals. If your
bridge supports directed mutations, keep the live receipt with the original
native registration. See [channel routing](channel-routing.md).

Client and proto 0.59.0 and skills 0.16.0 support protocol 29.15.
Add `native_binding: None` to `MessageDelivered` literals and
`reconciliation: None` to existing `PinnedMessageAcceptance` literals. Bridges
that opted in at this revision used `Reconcile` before submitting a pinned
report.

Client and proto 0.58.0 and skills 0.15.0 support protocol 29.14. Native
outbound dispatch requires a negotiated 29.14 connection and a bridge offer.
See the [channel routing guide](channel-routing.md) for the admission cut.
`MessageDelivered` literals now initialize `reply_handle`. This version is
available in source only.

Client and proto 0.57.0 and skills 0.14.0 support protocol 29.13. Route clients
check the live Configure version before resource discovery, fresh selection, or
pinned acceptance. Delivered-message Rust struct literals must initialize the
optional `source_locator` field. See [channel routing](channel-routing.md).

The Rust SDK packages needed to build standalone extensions are:

| Package | Direct internal package dependencies |
| --- | --- |
| `dpc-tau-actions` | none |
| `dpc-tau-blocking-notify-channel` | none |
| `dpc-tau-proto` | `dpc-tau-actions` |
| `dpc-tau-client` | `dpc-tau-blocking-notify-channel`, `dpc-tau-proto` |
| `dpc-tau-skills` (optional) | `dpc-tau-proto` |
| `dpc-tau-template` (optional) | none |

The SDK packages other than `dpc-tau-skills` support Rust 1.91. Skills uses the
workspace minimum of Rust 1.97.

When a release changes the complete closure, publish `dpc-tau-actions` and
`dpc-tau-blocking-notify-channel` first, followed by `dpc-tau-proto`, then
`dpc-tau-client`. Rust source continues to import these packages as
`tau_actions`, `tau_blocking_notify_channel`, `tau_proto`, and `tau_client`.
Publish `dpc-tau-skills` after its exact protocol dependency.
The optional `dpc-tau-template` package is imported as `tau_template` and can be
published independently; neither the client nor protocol depends on it.

## Pre-release verification

Before publishing SDK packages or an application release, run:

```bash
./.config/selfci/check-sdk-packages.sh
```

The check covers the full crates.io publication closure, local package archives,
and SDK consumer, including the full real-Cargo build-identity regression matrix.
The publication-closure check validates metadata, dependency order, archive
contents, literal includes, and release-owned snapshots. The matrix checks
caller-owned revision/dirty metadata and Cargo's rebuild and no-rebuild behavior in isolated
Git fixtures. To investigate the matrix helper, run it directly with
`python3 .config/selfci/check-build-metadata.py`.

Normal SelfCI, including `TAU_CI_FULL`, does not run the publication-closure check
or the matrix; regular Rust metadata tests still run in the workspace suite. The pre-release matrix fetches
shared dependencies once and uses fresh fixture-owned build artifacts. All
scenario builds run locked and offline. It avoids persistent fixture caching so
repeated or concurrent runs cannot invalidate its no-rebuild assertions.

After publication, `./.config/selfci/check-sdk-packages.sh --registry` verifies
the registry-only consumers without repeating these local pre-release checks.
In both modes, the check uses Rust 1.91 for the core SDK and Rust 1.97
for the mixed client, proto, and skills consumer. Nix pins both toolchains.
Verification does not authorize publication, tagging, or activation.

## Capture the verified dry-run archive

Follow the dependency order above. For each unpublished SDK package, confirm
that the official crates.io sparse index has no entry for the exact version.
From the clean release checkout, set `crate` and `version` to the exact package
name and version, then run the block below in Bash. Use a fresh target
directory for each dry run and keep it and the log through the release handoff.

```bash
(
  set -euo pipefail
  shopt -s globstar nullglob
  run=$(mktemp -d)
  printf 'Dry-run evidence directory: %s\n' "$run"
  CARGO_PROFILE_DEV_DEBUG=false cargo publish --locked --dry-run \
    --package "$crate" --target-dir "$run/target" 2>&1 | tee "$run/dry-run.log"

  file="$crate-$version.crate"
  staging="$run/target/package"
  source_archive=
  for candidate in "$staging/$file" "$staging"/tmp-{crate,registry}/**/"$file"; do
    [[ -f "$candidate" ]] || continue
    if [[ -z "$source_archive" ]]; then
      source_archive=$candidate
    elif ! cmp -s "$source_archive" "$candidate"; then
      printf 'Staged archives disagree: %s and %s\n' "$source_archive" "$candidate" >&2
      exit 1
    fi
  done
  if [[ -z "$source_archive" ]]; then
    printf 'No staged archive for %s in %s\n' "$file" "$staging" >&2
    exit 1
  fi
  cp "$source_archive" "$run/$file"
  sha256sum "$run/$file" | tee "$run/sha256"
)
```

Before the separately authorized upload, confirm that the preserved
archive's `.cargo_vcs_info.json` identifies the clean release commit.
After the upload, confirm that the official sparse-index entry for the exact
version is unyanked and that its checksum matches the preserved SHA-256.
Download the official archive and confirm that it matches the preserved copy
byte for byte before moving on to a dependent package. Run the registry-only
consumer check after all uploads and before tagging.

If capture fails or you lose the capture path at handoff, use the original
dry run's log and recorded source to recover the exact archive from its
target directory. Accept the recovered archive only if you can trace it to
that successful run, all matching staged copies agree, its clean Cargo VCS
metadata identifies the release commit, and its hash matches any recorded
dry-run hash. Perform the same index and download checks. If you cannot
establish the original bytes, stop: a repackaged or downloaded archive
cannot serve as dry-run evidence.

## Shared templates 0.1.0

`dpc-tau-template` 0.1.0 is published. It extracts strict, unescaped
Handlebars rendering and identity-helper argument handling. The random helper
retains Tau's permissive length syntax; the stable helper requires exactly one
unsigned length from 1 to 64 and rejects hash arguments. Callbacks receive the
root render context and own generation. The crate imposes no alphabet, randomness,
stable derivation, or identity registry.

This independent package does not change the protocol or require a client/proto
version bump. Package readiness checks covered its archive and a fresh Rust 1.91
consumer.

The package was published from `2d8544dfca6d2ea3cee6e5be2409f6e538dd0378`
after independent source review, full SelfCI, and a locked, verified publish
dry-run passed. Its official sparse-index entry is unyanked. The downloaded
registry archive equals the dry-run archive byte-for-byte, with SHA-256
`46b5e19e9b29de344135866b2c430a2ebf730f8b37f884e0f0d7d83155a89677`.
Its clean Cargo VCS metadata and all packaged source files identify that exact
source.

The registry-only SDK consumer passed all 24 tests on Rust 1.91 with an initially
empty `CARGO_HOME` and no local dependency patches, including shared template
rendering and identity helper behavior. After registry acceptance,
`dpc-tau-template-v0.1.0` was pushed through Radicle and verified at the exact
source in the publishing namespace. The GitHub tag was not verified. Existing
SDK tags remain unchanged.
No other package was republished, and no application release, trunk push,
runtime activation, or restart occurred. This separate acceptance record does
not modify the published source or archive.

## Package and protocol versions

### Source SDK 0.56.0 and skills 0.13.0 (protocol 29.12, unpublished)

This source-only update exposes types for adapters in `tau_proto::channel_route`.
Use them to encode printable resource selectors and represent authenticated
native resource scopes. The update adds no operations for route assignment,
delivery, or authorization.

### Source SDK 0.55.0 and skills 0.12.0 (protocol 29.12, unpublished)

If the live Configure version passes
`ProtocolVersion::supports_private_action_results`, a configured action owner
can complete the original invocation without a public report by sending
`HarnessInputMessage::PrivateActionResult` with an `ActionResult`. Withhold
private output on older hosts. Before pasting an invite, upgrade to a CLI with
GCCP connect redaction.

### Source SDK 0.54.0 and skills 0.11.0 (protocol 29.11, unpublished)

Use `PromptFragment::with_section` to choose where a fragment appears in the
stock system prompt. Existing constructors keep the default for the fragment's
source. To keep that default in a Rust struct literal, add `section: None`.
Older harnesses ignore the field. See [agent roles](agent-roles.md) for ordering
and migration.

### SDK 0.53.0 and skills 0.10.0 (protocol 29.10)

Before emitting `MessageMovedReported`, check the harness's Configure version
with `ProtocolVersion::supports_message_moves`. Include the original message
reference and optional source and destination display labels. Bridges send no
fallback report to older or unversioned hosts. The harness skips move events
for older subscribers and interceptors. Older harnesses cannot replay journals
that contain moves.

We published all three SDK packages to crates.io on December 6, 2026 (UTC)
from revision `552d786defef7782faed438e7c372bd300a83fe8`. Source review, standard
SelfCI, the SDK prerelease check, and locked, verified publish dry runs passed.
For each package, the unyanked registry entry and the downloaded archive
matched the dry-run archive's checksum. The downloaded archives matched the
dry-run archives byte for byte and identified that clean revision.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` 0.53.0 | `0118feb0d4bb8b14be49ff31bfae81745cfefe18f414b3f5bee7ab7341d29ae7` |
| `dpc-tau-client` 0.53.0 | `2727c4c166865468784310610992530baaafa97dbe3f80917c760f6f2036898e` |
| `dpc-tau-skills` 0.10.0 | `7ff92c8f49e09ca64e8427af93f753f938395fc0ae66ec0147afeadbeb5424df` |

Starting with an empty Cargo home, the registry-only consumer passed all 32
tests on Rust 1.91. A mixed client/proto/skills consumer built from the
registry without patches. In the Radicle publishing namespace, all three
package-version tags point to the source revision. The release left trunk
unchanged and did not publish or activate an application.

### Source SDK 0.52.0 and skills 0.9.0 (protocol 29.9, unpublished)

Pass `ClientHandle::submit_captured_turn_detached` the live Configure's
`harness_protocol_version`, the target `agent_id`, one optional `ctx_id`,
`delivery_delay`, the unsplit `ContextMessage`, and an ordered
`Vec<ContextMessage>`. The caller splits the utterance and assigns per-part IDs.
For the split form, provide 2–16 parts. The unsplit fallback and all parts must
fit within 64 KiB combined, measured by `ContextMessage::content_bytes`
including rich metadata.
The call requires no permission declaration.

For protocol major 29 with minor 9 or later, the SDK sends one transient internal
prompt request with content
`{kind: "data", content: <unsplit>, captured_turn: {parts: [...]}}`.
For older or unversioned hosts, it chooses ordinary unsplit Data before sending.
Detached success confirms local enqueue. Do not send a fallback after a delivery
error or timeout.

When rebuilding, add `CapturedTurn` to exhaustive matches on
`InternalPromptContent`. Older binaries can read the fallback from new facts.
The client and protocol packages pin to 0.52.0. If your extension uses
`dpc-tau-skills`, update it alongside them.

### SDK 0.51.0 and skills 0.8.0 (protocol 29.8)

Use `tau_proto::BlobHasher` to compute the upload key as you produce payload
chunks. You don't need to know their total size. New uploads use `MetadataV2`.
Existing blobs keep their keys and still verify under their original schemes.
Upgrade the harness and blob or image peers together.
See [blob transfers](blobs.md#consumer-api) for the API and test vector.

The planned release includes `dpc-tau-client` 0.51.0 and `dpc-tau-skills` 0.8.0.
Both pin `dpc-tau-proto` at `=0.51.0`. If your extension uses both, update them
together. The support packages remain at 0.1.0. This release covers SDK packages
only.

### SDK 0.50.0 and skills 0.7.0 (protocol 29.7)

Use `EventDelivery::prompt_trigger_fresh` to check whether the trigger for a
live `agent.prompt_started` belongs entirely to the current harness run.
For speech or other side effects, act on live prompt starts with `Some(true)`
and skip `Some(false)` and `None`. That keeps Avatar from speaking recovered
work when a session resumes. A new prompt can carry conversation history, and
reconnecting an observer does not reset the harness run.

`dpc-tau-client` 0.50.0 and `dpc-tau-skills` 0.7.0 both pin
`dpc-tau-proto` at `=0.50.0`. If your extension uses both, upgrade them together
so they share the same Rust protocol types. The support packages remain at
0.1.0.

### Published SDK 0.49.0 and skills 0.6.0 (protocol 29.5)

`MessageDelivered::display_text` lets an extension supply a plain-text verbose
transcript body without changing the `text` the agent receives. A protocol 29.4
peer can ignore the hint and continue displaying `text`.

`UiDebugEventStatsRequest::extension_name` takes `Option<ExtensionName>`.
For the existing per-extension report, pass the configured name in `Some`.
For a bounded connection overview, pass `None` on a harness that supports
protocol 29.4 or newer.

`dpc-tau-client` pins `dpc-tau-proto` at `=0.49.0`. Subscribe to
`agent.attention_requested` to receive live requests with the agent's identity
and the action it needs from the user. The packaged SDK fixture checks that a
standalone extension can decode the typed event when it arrives.

Protocol 29.3 added optional presentation metadata to passive appends and
extension prompt sources. Protocol 29.2 peers can ignore the new fields.

`dpc-tau-skills` **0.6.0** pins `dpc-tau-proto`
at `=0.49.0`, matching the client. Skills exposes proto types, so extensions
such as the Zulip bridge need skills 0.6.0 to share the client's Rust proto
types. Verify skills outside the Rust 1.91 SDK suite with Rust 1.97 or newer.

We published proto, client, and skills, in that order, on December 2, 2026
(UTC) from `70635f37bb9d76f56c8ad362f4ee8783da0d64c7`. The release covers the
SDK packages only. This revision passed independent review, standard SelfCI,
the full SDK prerelease check, and locked publish dry runs with verification
enabled. The registry archives match the dry-run archives byte for byte.
The Cargo VCS metadata in those archives and all three SDK tags on Radicle
point to the same clean source revision.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` 0.49.0 | `d0eebceb65ac3f0eaa1115d018080a51703ebb53daeb0bdeae78a813bde9a50a` |
| `dpc-tau-client` 0.49.0 | `243d8f1abe543bd4bce324374b3d8dd88b15ba7e571b5fb205b5976518bc9093` |
| `dpc-tau-skills` 0.6.0 | `f80737a717acd8461ac119e6b65ef103f97747f8c3d3fadf86a8f96bebfffdf8` |

The unpatched registry-only consumer passed all 29 tests on Rust 1.91 with a
fresh `CARGO_HOME`. With the updated pins, the Zulip dependency graph resolved
to skills 0.6.0 and a single proto version, 0.49.0. The existing support
packages remain at 0.1.0.

### Published SDK 0.48.0 and skills 0.5.0

To build extensions against the previous SDK, pair the published
`dpc-tau-skills` 0.5.0 with `dpc-tau-client` 0.48.0. Both pin `dpc-tau-proto`
at `=0.48.0`.

### Unpublished SDK 0.47.0: owner-served guides (protocol 29.1)

`dpc-tau-client` pins `dpc-tau-proto` at `=0.47.0`. The source adds
`ExtensionBuilder::packaged_guides`. Use it to supply capture, declaration and
live-read callbacks for your extension's explicit package assets. The adapter
registers readiness, negotiates the protocol, stages fresh registries and
answers directed reads. `tau-skills` is not a new dependency of the published
SDK. Before their guides can become available, the external Slack, Zulip and
PIM guide producers must migrate their path-only declarations, rebuild against
matching packages or source, and coordinate deployment. This source change
does not publish packages or update external deployments.

### Published SDK 0.42.0: harness-owned provider retries

Protocol **27.0** introduces the provider-attempt admission capability and the
content-free Prepare/Prepared/Ready exchange, followed by a single-use
Execute/Release grant. Providers report finite failures; the harness alone
commits retry debt, assigns fresh successor prompt IDs, and owns delays,
cooldowns and manual claims. A materialized prompt is never parked for replay.
Providers keep their finite backend classification, credentials and bounded
transport repair.

Configured extensions must rebuild together; the major-version gate rejects
26.x before Configure. `dpc-tau-proto` and `dpc-tau-client` **0.42.0** were
published, proto before client, from clean reviewed source
`93b294539d4dd4190e2e52121ad6ba7595b18bda` on November 15, 2026 (UTC).
The client pins proto `=0.42.0`. The source passed full SelfCI before publication.
Both locked, verified publish dry-runs passed, and each official sparse-index
entry is unyanked. Downloaded registry archives equal the dry-run archives
byte-for-byte, carry that exact clean Cargo VCS identity, and contain packaged
source files matching that revision byte-for-byte.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `967381f8d5e8eee3e838105de1dc1eee36367a2edfc210f42d7f509778ef4787` |
| `dpc-tau-client` | `9acc3f35c2125dbf216a95493715d3718921e376917fb732209d7ed1c2649871` |

The package-archive consumer and an unpatched registry-only consumer with an
initially empty `CARGO_HOME` each passed all 25 tests on Rust 1.91. The release
check now expects proto `=0.42.0` and protocol `27.0`; this bookkeeping does not
change the published package sources. Existing support packages remain at
`=0.1.0` and were not republished.

Extensions rebuilding for the updated core must use this SDK. Publication does
not deploy the updated core or migrate external extensions. No application
publication, source/trunk push, tag push,
installation, runtime activation, or restart occurred. Source-identifying SDK
tags remain pending separate authorization, so registry publication is verified
but the usual tag-complete release workflow remains incomplete.

### Published SDK 0.41.0: envelope admission times

Protocol 26.0 requires continuation admission time on the wire. Providers use
these clocks to render stable UTC envelope attributes across retries. Older
ChatCompletions providers validate the exact untimed continuation steer, so
configured extensions must rebuild together; the major-version gate rejects
25.x before configuration. Summary-request time remains optional for ordinary
prompts and unknown historical clocks. Fresh summary producers supply the nonzero
original admission clock; each live continuation supplies its own nonzero
transaction clock. Explicit zero continuation time preserves unknown history
without migrating or retimestamping it.
Rust consumers must initialize `AgentPromptCreated.summary_time` and
`LocalSummaryContinuationStep.recorded_at` when rebuilt. Rendered envelopes omit
unknown clocks. `dpc-tau-proto` and `dpc-tau-client` 0.41.0 were published earlier
on November 15, 2026 (UTC), with an exact internal proto dependency. Their
official sparse-index entries are unyanked. That publication did not activate a
runtime.

### Published SDK 0.38.0: contextual edit projection

`dpc-tau-proto` and `dpc-tau-client` **0.38.0** keep protocol **25.2**
and the existing wire DTOs. The public Rust `MessageFactProjection.item` is now
optional: after validation, known-equal edits yield `item = None` and
`activates_model = false`, with no model item or wake. Raw canonical facts remain available to journals,
UI and subscribers. Consumers rebuilding against this SDK must handle the
optional projection item. Existing 0.36.0 and
0.37.0 producers need no migration for the rendering correction.

Text-changing edits use bounded contextual line hunks through the workspace's
existing `similar` dependency. Work admission is deterministic rather than
wall-clock-based, with an explicitly abbreviated linear fallback. Long-line
windows include byte offsets and omission markers around the first change. Line-ending
changes remain observable. Known text equality also suppresses model-facing
metadata-only updates; their exact metadata remains canonical. Envelope framing
is unchanged.

The client pins proto `=0.38.0`. Both packages were published from reviewed,
full-SelfCI-tested revision `f2e3ed5f56351bcb18a8acd648a5068c10eab119`,
with proto published before client on November 12, 2026 (UTC). Existing support
dependencies remain `=0.1.0` and were not republished.

Both official sparse-index entries are unyanked. Their downloaded archives equal
the locked, verified publish dry-run archives byte-for-byte. Clean Cargo VCS
metadata identifies that exact source, and all packaged source files match it.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `e3e39117debb2befdcea195174442747f3bfc10ed2f793e3ad5b2bc7ceb89695` |
| `dpc-tau-client` | `5eb23e2785945351fe804ba9438adada3f6b8d3bb277176f2b2499bb32a215d2` |

The registry-only SDK consumer passed all 25 tests on Rust 1.91 with an initially
empty Cargo home and no local dependency patches, including contextual edit
projection and unchanged-text suppression. This acceptance record does not alter
the published package sources.

After registry acceptance, `dpc-tau-proto-v0.38.0` and
`dpc-tau-client-v0.38.0` were pushed via Radicle and publicly verified in the
publishing namespace at `f2e3ed5f56351bcb18a8acd648a5068c10eab119`. A fresh
public HTTPS fetch succeeded. The trunk push remains a separate next step.

Publication does not install or activate a runtime, restart services, or update
external consumers. Core source publication is separately authorized; final
consumer and flake pins follow producer integration.

### Published SDK 0.37.0: concise edit notifications

`dpc-tau-proto` and `dpc-tau-client` **0.37.0** advertise protocol **25.2**.
The client pins proto `=0.37.0`. Both packages were published from reviewed,
full-SelfCI-tested revision `47260250b5682131cf3c6e169e76b1067b0d74bb`,
with proto published before client on November 12, 2026 (UTC). Existing support dependencies
remain `=0.1.0` and were not republished.

Both official sparse-index entries are unyanked. Their downloaded archives equal
the locked, verified publish dry-run archives byte-for-byte. Clean Cargo VCS
metadata identifies that exact source, and all packaged source files match it.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `92f88edb36c374b1d393d8a67735bbfc8949479a907d3ce623849aa4846b0686` |
| `dpc-tau-client` | `569e6c7dd393d30a1c8f1e81892dd5d2c88acf59f8d2f9fd39958e7a296751d0` |

The registry-only SDK consumer passed all 25 tests on Rust 1.91 with an initially
empty Cargo home and no local dependency patches. The tests included a native edit
snapshot round-trip through report CBOR. This acceptance record does not alter
the published package sources.

Producers may populate `MessageEdited.previous_text` with the native snapshot
immediately before the edit, after their existing identity/admission checks. `text` stays the
full replacement, which may be empty. Updated core emits a separate stateless diff
notification per edit. A missing snapshot or one over 131,072 bytes produces an
explicit unavailable-before notice; a known empty snapshot is distinct from a missing one.
Existing 0.36.0 consumers remain compatible and may migrate independently.
Adopters assume new core without new feature negotiation or fallback. Slack's
native `previous_message.text` and Zulip's `orig_content` population remain
separate producer work; no Rostra edit events are introduced.

No application release, source/trunk or tag push, installation, runtime activation,
restart or external consumer migration was performed. Remote source-identifying
SDK tags remain pending separate authorization.

### Published SDK 0.36.0: receipt-based delivery advice

`dpc-tau-proto` and `dpc-tau-client` **0.36.0** use protocol **25.1**.
The client pins proto `=0.36.0`. Both packages were published from revision
`aecf334a3933a79b47f4aeb194e45f6d8cead972`,
proto before client, on November 12, 2026 (UTC). The implementation source was
reviewed and full SelfCI passed. Both official sparse-index entries are unyanked. Their downloaded archives equal
the verified, locked
publish dry-run archives byte-for-byte, identify that clean source in Cargo VCS
metadata, and contain packaged source files that match that revision byte-for-byte.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `82eaee6a4f288c88a0ecefa00662e869f88f221bb9b47681b39ea441591486f5` |
| `dpc-tau-client` | `a6d99739a1324ac40bf1fbf4d7b8f286ce79933743fab2b6b178b42631564dff` |

The package-archive and unpatched registry-only consumers each passed all 24 tests
on Rust 1.91. Existing support packages `dpc-tau-actions` and
`dpc-tau-blocking-notify-channel` remain at `=0.1.0`; neither was republished.
The release check now expects proto `=0.36.0` and protocol `25.1` and supplies
the new optional delay field in its existing peer-review fixture. The release-check fix and bookkeeping changes do not alter the
published package sources.

Typed recipient input supports optional `delivery_delay: Option<Duration>`.
The harness queues input immediately, resolves finite advice from receipt, and
coalesces eligible context when an authorized activation runs. Exact MAX is
pull-only; omission keeps source defaults. Timers explicitly choose zero after firing.

`MessageAcceptanceClient::start_pending_request(session_id, agent_id)` returns
correlation for the manual loop's `MessagePendingResult`. Its publisher-scoped
snapshot reflects current scheduler ownership, not provider delivery or retained
acceptance. The [consumer guide](source-delivery.md) covers unresolved accounting,
reconnects, native bridge policy and the complete core ingress boundary.

Deploy updated core before adopting consumers, and migrate GCCP, Slack and
remaining producers separately. The additive minor lets unrelated 25.x extensions
continue without a coordinated rebuild. New consumers assume the new core; no
negotiation or fallback was added.

This SDK-only publication does not imply an application release, installation,
runtime activation, restart or external consumer migration. No source/trunk or
tag push was authorized or performed. Remote source-identifying SDK tags remain
pending separate authorization; registry availability was verified independently.

### Published SDK 0.35.0: coherent context producers and authority

`dpc-tau-proto` and `dpc-tau-client` **0.35.0** use protocol **25.0**.
Both packages were published from reviewed, SelfCI-tested revision
`e6b1531129a10c88fb4f813275b83d84d938d6aa`. The client requires proto
`=0.35.0`. Both official sparse-index entries are unyanked. The downloaded
registry archives match their index checksums, identify that clean revision in
Cargo VCS metadata, and contain byte-identical Rust sources.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `06a59b12844efe0a344fbd1a5835d07083cbc89409f099ad010b84b37bd70b5b` |
| `dpc-tau-client` | `6985e2d58b5b0590ab1a2607adb3ae9089e73f42d43d52cafee5a624c00566d4` |

This release combines shared `ContextMessage`/`ContextNotice` producer content,
typed `ToolOutput` and process/retention metadata, canonical `WorkStatusSnapshot`,
and explicit context authority and discovery scope. Extension producers must
migrate together; there is no compatibility inference. See
[context authority](context-authority.md) for the source classifications and
`InternalPromptContent::Notice` versus `Data` migration.

This SDK-only publication does not imply an application release, installation,
runtime activation, restart, or out-of-tree extension migration.

### Published SDK 0.32.0: compact connection display

`dpc-tau-proto` and `dpc-tau-client` 0.32.0 use protocol **23.4**.
`MessageDelivered` adds optional
`connection_id: Option<std::num::NonZeroU64>`; constructors default it to `None`.
The wire value is a positive integer, rendered as a decimal `connection_id`
attribute of at most 20 digits instead of `sender_ref`. Canonical sender identity
remains internal and unchanged. This handle identifies a connection, not a
sender, and grants no routing authority. Its publisher owns allocation and
lookup and must never reassign it to a different connection.

Acceptance freezes the first display snapshot, including absence. A retry that
changes only `connection_id` matches without another fact or wake. All previous
v2 digest inputs remain unchanged; canonical sender, body, notice, and other
content still participate. Both SDK acceptance methods reject connection-bearing
requests below 23.4, retain notice-only support on 23.3, and plain acceptance on
23.2 within major 23. Ordinary report producers must check Configure themselves
if they require the compact display.

Proto and then client were published on November 10, 2026 from
`460196c1707ddc1d0fb837445cf14131fef60821`. Independent source review, full
SelfCI, archive-consumer checks on Rust 1.91, and locked, verified publish
dry-runs passed before publication.

Both official sparse-index entries are unyanked. The downloaded registry archives
match the candidate archives byte-for-byte, and their clean Cargo VCS metadata
identifies that exact source. Every packaged source file matches that source.
The client pins proto at `=0.32.0`; actions and blocking-notify-channel remain at `=0.1.0`.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `fc5cd9fbcf1499f4df1cc7dc105b846b202dd9d595a97c51e619562cdd1b99d5` |
| `dpc-tau-client` | `155907f99de9527892f77c948aef3f6fec2f6a4e86b9d1d5d5a84811b5a2d70a` |

The registry-only consumer passed all 23 tests on Rust 1.91 with an initially
empty `CARGO_HOME` and no local dependency patches. Its wire checks exercise
both acceptance methods across connection-bearing 23.4, notice-only 23.3,
and plain 23.2 requests.

After registry verification, the `dpc-tau-proto-v0.32.0` and
`dpc-tau-client-v0.32.0` tags were pushed and verified at that exact source on
GitHub and the Radicle publishing namespace. This acceptance record does not
change the tagged source or registry bytes. Published 0.31.0 artifacts and tags remain
immutable. This SDK-only release does not advance trunk, publish the application,
or activate any runtime.

### Published SDK 0.31.0: context-scoped incoming guidance

Published proto and client 0.31.0 use protocol **23.3**. `MessageDelivered` adds
optional `incoming_notice: Option<MessageIncomingNotice>`; initialize it to
`None` in existing struct literals. Constructors leave it absent by default.
`MessageIncomingNotice::new(scope, text)` validates a nonempty scope of at most
256 UTF-8 bytes and text of at most 64 KiB UTF-8. `scope()` and `text()` borrow
those values.

Bridges must derive scope from their authenticated/configured endpoint, not a
remotely claimed sender or transient connection, and attach their local snapshot
to each report. The harness namespaces scope by canonical publisher, shows the
first nonempty notice per selected agent context, and rearms after compaction.
The harness preserves empty text but neither displays nor counts it. Changes to
notice text wait for the next context. Remote bodies and sender-configured
notices are not deduplicated.

Acceptance includes the immutable notice snapshot in content matching. Retrying
an accepted ID after changing the notice is a conflict, not a configuration
update. Both SDK acceptance entry points reject notice-bearing requests below
23.3; requests without a notice still work with 23.2. Ordinary report producers
that require guidance must check Configure themselves rather than assume older
hosts will retain the field.

Proto and then client were published on November 10, 2026 from
`b970ba0031d18044ce01127757221efdb98d1634`. A release-preparation change
corrected stale package checks to require proto `=0.31.0` and protocol 23.3,
and added external-consumer wire coverage for both acceptance methods.
Independent review, full SelfCI, archive-consumer checks on Rust 1.91, and
locked, verified publish dry-runs passed before publication.

Both official sparse-index entries are unyanked. Downloaded registry archives
match the candidate archives byte-for-byte and carry clean Cargo VCS metadata for
that exact source. Every packaged source file matches that source. The client
pins proto at `=0.31.0`; actions and blocking-notify-channel remain at `=0.1.0`.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `62997b4dea1b59bbbf3b1d17f1d5ba5611bd6c21dcbdb60f288fe2500abfce5b` |
| `dpc-tau-client` | `ca6745c872793e824088ff762df0de3563d4bce4d01406ba5da4905cea4ccb75` |

The registry-only consumer passed all 23 tests on Rust 1.91 with an initially
empty `CARGO_HOME` and no local dependency patches. Its wire checks verify that
both acceptance methods reject notice-bearing requests on 23.2 without output,
accept them on 23.3, and retain notice-free acceptance on 23.2.
After registry verification, `dpc-tau-proto-v0.31.0` and
`dpc-tau-client-v0.31.0` were pushed and verified at the exact source on GitHub
and the Radicle publishing namespace.

This acceptance record does not alter the tagged source or registry bytes.
The SDK-only release does not advance trunk, publish the application, or
activate a runtime.

### Published SDK 0.30.0: canonical message acceptance

Published proto and client 0.30.0 use protocol **23.2**.
`MessageAcceptanceClient` provides an opt-in, bounded, nonblocking request sender. The extension's receive loop
handles correlated `MessageAcceptanceResult` outcomes. A successful enqueue does
not mean the message was accepted. `Accepted { duplicate }` identifies canonical
acceptance within retained history; `Rejected` refuses the current RPC, not every
earlier attempt with that ID. `Unknown` leaves completion uncertain, including
when authoritative recipient history is unavailable. Missing or incompatible
harness versions fail locally before sending.

`start_request` uses `MessageAcceptanceMode::AcceptNew`; `start_existing_request`
uses `ExistingOnly` through the same version guard, correlation and serialized
core admission. Existing-only returns matching retained acceptance or refuses
authoritative absence without appending. Rate-limited bridges can therefore
re-ACK valid, identical, currently authorized retries without accepting new input.
Current consent/authority still applies; changed-content ID reuse is not a valid
retry, and refusal never claims that the ID was historically unaccepted. Both
modes first ship in protocol 23.2. Both methods require 23.2 or later in major 23;
an older runtime could ignore the mode field and admit new input.

For an identical retry, the harness retains one marked canonical message fact,
including after replay. Acceptance does not guarantee fsync, crash-tail survival,
execution, or exactly-once effects. Ordinary message reports keep their existing
behavior. The API neither creates agents automatically nor adds an envelope.

Proto and then client were published on November 10, 2026 from
`d433f67ec5b9ae2e33a03c3aacbd537b51c777de`. Full SelfCI and locked, verified
publish dry-runs passed before publication. Both official sparse-index entries
are unyanked; downloaded registry archives match the regenerated candidate
archives byte-for-byte and contain clean Cargo VCS metadata for that source.
The client pins proto at `=0.30.0`.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `fb005facd5389d7c87ab346002b00ad5f3bcc5039ac73f2797a56f36ada04aed` |
| `dpc-tau-client` | `ea69790b3895d8a2721940debb388ab3090639782dd7e751df1d6a0d73c6d011` |

The registry-only consumer passed all 22 tests on Rust 1.91 with an initially
empty `CARGO_HOME` and no local dependency patches. After registry verification,
`dpc-tau-proto-v0.30.0` and `dpc-tau-client-v0.30.0` were pushed and verified at
the exact source on GitHub and the Radicle publishing namespace. This acceptance
record does not change the tagged source or registry bytes.

The unchanged actions and blocking-notify-channel packages remain at 0.1.0.
This SDK-only release does not advance trunk, publish the application, or activate
any runtime.

### Published SDK 0.29.1: artifact tool-input domain type

Published proto/client 0.29.1 retain protocol 23.1.
`tau_proto::ArtifactReference` is the shared tool/UI input type: it deserializes
bare 24-digit lowercase hex keys (preferred), plain `tau-artifact:KEY` URIs, and Markdown autolinks, normalizes to
`ArtifactKey`, and serializes only bare keys. Tool argument structs should use
this type instead of implementing local parsers. `ArtifactKey` remains strict
for wire/history identity fields. Shell export now returns a bare key.

Proto and then client were published from source revision
`841c0854b5d58fba479be2934c0cd66a072428cb`; client pins proto at `=0.29.1`.
Both registry archives match the prepared archives byte-for-byte, have clean
Cargo VCS metadata for that revision, and are unyanked. Their SHA-256 values are
`07c7463492324dedce5d38a47592a1a379569d590f07b47d46a2b18482db21a2`
(proto) and
`4cfca6c813574d6d316c657ecaa073af4173f9f33a3debba9aa9f1f870cee43c`
(client). The registry-only consumer check passed all 21 tests on Rust 1.91
with an empty `CARGO_HOME` and no local patches. Both SDK source tags resolve to
that revision on Radicle and GitHub.

Within the packaged external closure, only the changed Slack and Zulip
artifact-input consumers adopt 0.29.1. Other packaged extensions retain their
exact 0.29.0 dependencies; Slack and Telegram also retain a dev-only proto 0.16.0 lock entry.
Discord is maintained separately and is not a core flake input or native package.
The unchanged actions and blocking-notify-channel leaf packages remain 0.1.0.
SDK publication and downstream dependency updates do not authorize runtime
activation, installation, or restarts.

### SDK 0.29.0: protocol 23.1

The prepared proto/client **0.29.0** packages contain the current protocol
**23.1** source. Published SDK 0.28.0 advertises protocol 21.0 and cannot
connect to a protocol-23 harness. Both SDK crates advance to the next pre-1.0
minor because public Rust types changed incompatibly. The published 0.1.0
actions and blocking-notify-channel leaf packages remain unchanged. Publish
proto first, then client; client pins proto exactly at `=0.29.0`.

External extensions should pin `dpc-tau-proto` and `dpc-tau-client` to
`=0.29.0`, regenerate their Cargo lockfiles, and rebuild. Do not bypass protocol
admission. Depending on the APIs your extension uses, migration from 0.28.0
requires these changes:

- `ArtifactOp::Begin` now requires `identity: ArtifactIdentity`. New uploads
  use `ArtifactIdentity::anonymous()` or `ArtifactIdentity::metadata(...)`.
  `ArtifactDescriptor` also carries `identity`; use
  `ArtifactDescriptor::from_bytes(bytes, identity)` for new objects and
  `descriptor.verify(bytes)` to verify the complete metadata-bound identity.
  `ArtifactDescriptor::new` still represents historical payload-only objects.
  Prefer the SDK upload/download helpers over reproducing the hashing scheme.
- Exhaustive `ToolResultPresentation` matches must handle
  `NativeCapturedOutput`, a harness-owned foreground-output presentation. It is
  not a new extension streaming opt-in. Existing background receipts remain.
- Initialize `updated: Vec<String>` in `DiscoveryContextDelivery` literals.
  Omitted wire fields default to an empty list.
- `TrustedInternalSpan` gains an `envelope` field, and
  `ContentPart::HarnessInternalText` gains `envelope: Option<SemanticEnvelope>`;
  `ToolFinalOutput` gains an `outcome` field.
- `ArtifactListEntry.signature` and `TAU_INTERNAL_HEADER_NAME` were removed.
- The public `ToolOutputPage` DTO was removed without an SDK replacement.
  Harness `tool_output` replies now use tool-response serialization.
- `tool_completion_receipt(call_id,outcome)` now returns a map with `cause` and
  `outcome` keys instead of `original_tool_call_id` and `target_outcome`.
  Receipt parsers should use the new keys and the `"canceled"` spelling returned
  by `ToolCompletionOutcome::Cancelled.as_str()`.

The package check exercises the extracted archives on Rust 1.91, including
protocol 23.1, metadata-bound artifact uploads and verification, native output
presentation, and discovery update identities. Run it without arguments before
publication and with `--registry` after both uploads:

```console
./.config/selfci/check-sdk-packages.sh
./.config/selfci/check-sdk-packages.sh --registry
```

This SDK-only publication does not bump the application version, publish
application assets, migrate extension repositories, change flake pins, deploy,
restart services, or reset stored state. Source-identifying
`dpc-tau-proto-v0.29.0` and `dpc-tau-client-v0.29.0` tags follow successful
registry verification.

### Published SDK 0.28.0

The published 0.28.0 source uses protocol **21.0**, which adds ordered tool report, update,
and final-capture types, declaration-frozen policy, and receipt-only background
waits. Configured extensions and UI peers require a coordinated rebuild. The
SDK package version is **0.28.0**. Publication does not rebuild configured
extensions or activate runtimes. See
[SPEC-streamed-tool-output](../specs/SPEC-streamed-tool-output.md).

Protocol 20.0 / source SDK 0.28.0 remove deprecated full-digest artifact keys.
Only the fixed 24-lowercase-hex identity is accepted in references and typed DTOs.
Rebuild configured extensions and UI peers together before activation. Old full-key
typed image/history records and upload receipts no longer decode; plain-text
history, current short-key records, and physical full-digest object paths remain
unchanged. There is no migration; SDK publication does not deploy a runtime.

Proto and client 0.28.0 were published in dependency order on November 8, 2026
(UTC) from clean source `c3af02b03cd8362b3128550611dcb82b9ee0b278`, after final
SelfCI, normal merge-queue run 2, and locked verified publish dry-runs passed.
The merge queue preserved that source identity. Radicle canonical master and the
GitHub mirror both identified that revision before either upload.

Both official sparse-index entries are unyanked. Downloaded registry archives
match the verified dry-run archives byte for byte. Their checksums match the index.
Their Cargo VCS metadata identifies that clean source and the respective
`crates/tau-proto` and `crates/tau-client` directories:

| Package | SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `cb6c3e17345a659f933bb12ef3cb4f7b545b23ff3428adb3698ceac0e105d450` |
| `dpc-tau-client` | `251232d9d86d23626671df39d079fe8fddf7cb8c9788518cdfb9e900eab93114` |

The registry-only consumer passed all 18 tests on Rust 1.91.1 with a fresh Cargo
home and no local SDK patches. It checks protocol 21.0, the streamed output,
capture, frozen policy, receipt, and compaction-effectiveness surfaces, and
rejection of removed legacy artifact keys.

After registry acceptance, the source-identifying `dpc-tau-proto-v0.28.0` and
`dpc-tau-client-v0.28.0` tags were published at that source on Radicle and
GitHub. The unchanged 0.1.0 leaf packages were not republished. This publication
did not change the application version, publish an application release, migrate
external extensions, activate services, or reset stored state.

### Unpublished source SDK 0.27.0

Proto/client 0.27.0 targets protocol 19.1 and adds optional
`AgentCompacted.effectiveness`: four same-snapshot token estimates
(prefix and total before compaction, replacement and total after compaction)
with a versioned estimator identity.
Mixed 19.x readers can omit or ignore the field; missing measurements are unknown.
Source consumers constructing boundary literals must initialize the new field.
Provider usage fields, byte-growth policy, journal framing, and peer admission
are unchanged. This source change does not publish crates or activate runtimes.

### Unpublished source SDK 0.26.0

Proto/client 0.26.0 targets protocol 19.0 and emits artifact keys with 24 lowercase
hex digits (96-bit BLAKE3, no algorithm label). At that revision, parsers retained
full keys; protocol 20 removes them. Older peers cannot decode short keys, so configured
extensions and UIs must rebuild together. Journal framing and existing artifact
paths remain unchanged. This source update does not publish packages or activate
installed binaries.

Canonical-main bridge receivers require Configure's advertised protocol major to
match the SDK's compiled major, currently 21, and accept all minors within that
major. This replaces the stale guard for the feature's introduction in protocol
16.5. Missing revisions and other majors, including future majors, fail closed.
Ordinary receiver requests remain unchanged.

### Unpublished source SDK 0.25.0

Proto/client 0.25.0 targets protocol 18.0: fixed 32 MiB outer framing,
independent Configure artifact limits and larger chunked original objects.
Configured extensions and UI peers rebuild together; source Configure literals
must initialize `artifact_limits` and box `settings_files`, now a
`Box<BTreeMap<...>>` with unchanged wire encoding. Boxing keeps the startup-only
Configure size from inflating every runtime message enum after the addition of
`ArtifactLimits`. Client image/clipboard download defaults,
semantic producer budgets and durable record limits remain unchanged. No package
publication or runtime activation is implied.

### Unpublished source SDK 0.24.0

Proto/client 0.24.0 targets protocol 17.0. New typed size failures and
growth-stopped compaction recovery require configured extensions and UI peers
to rebuild together. Compaction reports and boundaries add an optional
ordinary-input byte comparison; Rust struct literals must initialize it.
Older journals remain readable with an unknown comparison. These source changes
do not publish packages or activate installed binaries.

### Published SDK 0.23.0

Proto/client 0.23.0 adds an opt-in shared build-script helper without changing
protocol 16.7. The helper verifies ownership of the selected source root and watches
Git state and tracked files so Cargo refreshes metadata after commits or dirty-state
changes. The no-argument `package_build_identity!()` reads the captured values at
compile time.
The helper reports unknown for tracked inputs it cannot reliably watch. The
integration recipe describes the missing-file, gitlink, and symlink limits.
Bundled extensions and core use the same helper; package stamps still take
precedence. See [the integration recipe](../crates/tau-client/README.md#build-identity).

Proto and client 0.23.0 were published in dependency order from clean source
`00206cb06b0d6634d632ed692d0b6165a9838157` after final SelfCI, merge-queue run 33,
and locked publish dry-runs passed. Both official sparse-index entries are
unyanked. Downloaded archives match the local publication archives and index
checksums. Their Cargo VCS metadata identifies that exact source and each
package's crate directory:

| Package | SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `e358f4110abb9ef6be08450bbf97bbf9f0b7c5882046697333ad0374f0de8c6c` |
| `dpc-tau-client` | `81e6998d9d7f3633e2053488f477b07a2a06a841f7ddc9dd76bb72631dc45d8e` |

The registry-only consumer passed all 15 tests on Rust 1.91 using a fresh Cargo
home without local SDK patches. At verification, GitHub and Radicle master
pointed to that source, as did the `dpc-tau-proto-v0.23.0` and
`dpc-tau-client-v0.23.0` tags on both remotes.
The 0.1.0 leaf packages and application version were unchanged. This publication
did not activate or restart any extension or service.

### Published SDK 0.22.0

Protocol 16.7 adds optional build identity to Hello. Proto/client source versions
are 0.22.0; the SDK leaf versions are unchanged. Existing 16.x peers remain
compatible, but producers must adopt the new field to report build metadata.
Publication does not rebuild or activate downstream extensions.
See [the client integration recipe](../crates/tau-client/README.md#build-identity).

The original recipe's plain `built` fallback is not a provenance guarantee:
ancestor discovery can attribute an archived package to an unrelated consumer's
repository, and Cargo can retain stale Git metadata after commits. The
temporary-directory archive test did not cover those cases. Prefer the corrected
0.23.0 capture helper or independently validated caller metadata; the 0.22.0 wire field and
shared runtime stamp support remain usable.

Proto and client 0.22.0 were published in dependency order from clean source
`c817c724fe995bef09091ad3efac22ee95ead9ca` after merge-queue run 32 and locked
publish dry-runs passed. Both official sparse-index entries are unyanked.
Downloaded registry archives match the index checksums and identify that exact
source and their respective crate directories in Cargo VCS metadata:

| Package | SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `1c4550e86e6ac0608309d7b1cdaec6893c9a5d984bf1d99fb19546b14cc0108e` |
| `dpc-tau-client` | `5ff750c6f72452f399a63e0bbfa4223bd99b3e5a1a61f2bf3ad24d00bbcb5045` |

The registry-only SDK consumer passed all 15 tests on Rust 1.91 with an isolated
Cargo home and no local SDK patches. At verification, GitHub and Radicle master
pointed to the published source. The `dpc-tau-proto-v0.22.0` and
`dpc-tau-client-v0.22.0` tags identify that source on both remotes. The unchanged
0.1.0 leaf packages were not republished.
Application tag `v0.3.0` remains at `3eae7dc621b3f2d2f953a182b85cde03c0037fbb`.
This SDK publication included no application release, deployment, configuration
change, or service restart.

### Published SDK 0.21.0

Protocol **16.6** adds optional typed message links and linked-message retrieval
metadata. A message's own ID, branch/thread `root_id`, immediate same-conversation
`previous_id`, and separate native `reply_to_id` let agents recover specific context
without a search or history-list interface. Bridges supply each link only with
reliable evidence; links are descriptive, not read or write capabilities.
Bridge-owned retrieval tools check current bridge policy and return untrusted
current content rather than an archive.
Proto/client versions are **0.21.0**, with client pinning proto `=0.21.0`; the leaf
packages remain 0.1.0. See the linked-message retrieval contract in
`specs/SPEC-external-message-reports-and-facts.md`.

Proto and client 0.21.0 were published in dependency order from
`fdba964291e17e16a25aec68ef85b949c9d5a2a0`. The verified official sparse-index
records are unyanked, and downloaded registry archives identify that exact source
in Cargo VCS metadata:

| Package | SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `2c532c8b5b1fe51bcdef03aadc8da00a1de9c79bcf7bf7487c9000c5dac024ac` |
| `dpc-tau-client` | `93afd8b82773d9989bac57504e9b9d9397035661d4d89ecf99299e9842cd1433` |

The source passed merge-queue run 18. GitHub and Radicle master identified the
published source at verification; both `dpc-tau-proto-v0.21.0` and
`dpc-tau-client-v0.21.0` tags identify it exactly. The registry-only SDK consumer
passed all 14 tests on Rust 1.91 without local dependency patches. Application tag
`v0.3.0` remains unchanged at `3eae7dc621b3f2d2f953a182b85cde03c0037fbb`.
Package publication does not deploy or activate any bridge, change live grants,
or restart services.

### Published SDK 0.20.0

Protocol **16.5** adds `BridgeReceiverTarget::{Ordinary, CanonicalMain}`.
`BridgeReceiverRequest.target` and `BridgeReceiverConfig.target` default to
`Ordinary`; existing Rust struct literals must supply the field. Proto/client
source versions are **0.20.0**, with client pinning proto `=0.20.0`; the leaf
packages remain 0.1.0. Package publication and activation are separate.

`BridgeReceiverClient::start_request` retains ordinary behavior. Bridges opting in
use `start_request_with_target(session_id, role, mode, target,
harness_protocol_version)` for every operation, passing Configure's advertised
revision. The client rejects canonical-main requests unless that revision is
16.5 or newer within 16.x, preventing older harnesses from ignoring the
constraint. Shared `resolution_mode` permits main Ensure without an explicit
role, but only with `register_on_start` and admitted input.

Harness config `tool_policy.canonical_main_only` lists exact final registered
internal tool names, such as `fedi_zulip_send` when the assigned tool prefix is
`fedi_zulip` and the local tool is `send`. Entries are exact tool names, not
instance names, aliases, groups, or tag patterns. Role/model grants and old prompt
snapshots cannot bypass the final committed-main identity check. A same-role worker
with a withheld `required_tools` entry fails prompt validation rather than
receiving the tool.

Receiver targeting and outbound tool restriction are separate controls; apply
both to a main-only bridge. Manage dedicated Zulip credentials, permitted DM
participants, routes, and prompt fragments in the deployment and bridge.
Serve bootstrap now targets canonical main when configured and rejects a
conflicting startup role. Tau skips previously admitted IDs and does not promote
or migrate old ordinary bootstrap agents. Bootstrap admission is at most once;
it does not guarantee model completion. You can also start a fixed session
without bootstrap prompt/id, then submit once with
`tau message '&SESSION' < recovery.txt` after readiness.
Use `tau serve --session SESSION --create` only for an absent session; use
`--existing` or the explicit `--create-or-existing` policy for restart.
Do not retry a message without checking delivery if you lost its acknowledgement.

Proto and client 0.20.0 were published in dependency order on November 4, 2026
from `70e8a4eb068c9daf427aa37853cac23bed8048e3`. Both official sparse-index
records are unyanked. The downloaded registry archives match the verified bytes
from locked dry-runs. Their Cargo VCS metadata identifies the same clean source:

| Package | SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `cc9bbcae914828b6bd22c752ddd2c473163ebb6d6c61ab93df0821d10638ecd9` |
| `dpc-tau-client` | `42e98315efa67bdbbfbdaa8fc0588c114ee5ee415ba5c9834d10324cfb260331` |

The registry-only SDK consumer passed all 13 tests on Rust 1.91 with a fresh,
isolated Cargo home and no local dependency patches. The source passed independent
review and final local CI, then landed through normal MQ. The immutable
`dpc-tau-proto-v0.20.0` and `dpc-tau-client-v0.20.0` tags identify the published
source on GitHub and the Radicle owner namespace. Application tag `v0.3.0` remains
unchanged. Zulip API adoption, deployment activation and service restarts remain
separate from this publication.

### Published SDK 0.19.0

Protocol **16.3** adds optional descriptive `mention_evidence` to
`MessageDelivered` and `MessageEdited`. Add `mention_evidence: None` to existing
public struct literals unless opting in; constructors default to absent.
Proto/client source versions are **0.19.0**, and client pins proto `=0.19.0`;
the two unchanged leaf packages remain 0.1.0.

The evidence carries independently optional bridge-self observations and a
potentially partial participant list. Optional validated UTF-8 byte spans map
participants to exact tokens in the final fact body. Unknown is not false; each edit
supplies current evidence or unknown, without inheriting metadata. Mentions, sender
admission, and reply capability do not establish an invitation to respond. The source API and projection
preserve existing participant disclosure policies and exact message text.

Protocol **16.4** also adds optional `reply_context` to delivered and edited
reports and facts. Add `reply_context: None` to existing public struct literals
unless opting in; constructors default to absent. When parent text is supplied,
the renderer projects one incoming fact as adjacent `message` and `quoted_message`
text parts. Reference-only replies and thread roots need no empty quote. Sender,
admission, routing, ownership, and activation remain those of the outer message.
Each edit supplies its chosen frozen snapshot; projection does not
inherit a prior quote.

Proto and client 0.19.0 were published in dependency order on November 4, 2026
from `170d4b513af0e2558788760fbe6aae7e8b7f8b19`. Both official sparse-index
records are unyanked. The downloaded archives match the verified dry-run bytes
and identify the same clean source in Cargo VCS metadata:

| Package | SHA-256 |
| --- | --- |
| `dpc-tau-proto` | `7c89a9f94ae029854a0a49118962032d0695fd11fd305c0c701d6357976e7d42` |
| `dpc-tau-client` | `caa0d58e339e3d4bc0c16661b256b09d3290c7502de89b3f2c830a5ca1469de1` |

The package check passed all 12 tests on Rust 1.91 using a fresh, isolated Cargo
home and only registry dependencies. The
`dpc-tau-proto-v0.19.0` and `dpc-tau-client-v0.19.0` tags identify that source on
Radicle and GitHub. Source publication used normal MQ and passed final local CI.

This SDK-only release is separate from application 0.3.0 and SDK 0.18.0; the
immutable application tag remains unchanged. Existing 16.x producers remain
admitted, and older readers may ignore the optional fields. To expose the new
metadata, update the producer's proto/client pins, rebuild the extension, and use
an updated harness. Publication does not deploy or activate those binaries.

### Published SDK 0.18.0

Protocol **16.2** adds typed discovery snapshots and passive delivery receipts.
The new public `discovery_items` field on `AgentInitializationContextSet` and
`discovery_context` fields on `AgentUserMessageInjected` and `RenderedPromptResult`
require a new Rust SDK minor line, **0.18.0**. The client pins proto `=0.18.0`;
the two unchanged leaf packages remain 0.1.0.

Consumers constructing these structs must supply the new fields. Discovery DTOs
describe applicable guidance, newly delivered text and preview content; a passive
receipt does not activate inference on its own. Missing fields in older
records default to empty or absent. Older 16.x extensions may ignore the metadata
and remain admitted; this addition does not require all extensions to rebuild.

Proto and client 0.18.0 were published on November 3, 2026 from
`3eae7dc621b3f2d2f953a182b85cde03c0037fbb` for application 0.3.0.
Both unyanked registry archives matched their verified dry-run checksums and clean
source identity. A fresh registry-only consumer passed all 11 tests on Rust 1.91.

### Published SDK 0.17.0

Protocol **16.1** adds optional `MessageDelivered.presentation`, with
`Some(MessagePresentation::Notification)` hiding model-facing message references,
sender references, and sender display. Constructors default to `None`; consumers
using struct literals must add `presentation: None` unless they opt in. Internal
identifiers, sender validation, acknowledgement, activation, and trust metadata
are unchanged. Older 16.x peers ignore the hint and keep full presentation, so
existing extensions do not need to rebuild.

The new public field breaks existing Rust struct literals, so this change uses
`dpc-tau-proto` and `dpc-tau-client` **0.17.0** while keeping wire protocol
**16.1**. The client pins proto `=0.17.0`; both leaf packages remain 0.1.0.
Both packages are published and have passed registry-only consumer acceptance;
see the acceptance record below. Activation remains separate.

### Published SDK 0.16.0

Protocol **16.0** and proto/client SDK **0.16.0** add an optional canonical session
main identity and peer-message review. The client pins proto `=0.16.0`; the two
leaf packages remain 0.1.0. Both packages are published and have passed
registry-only consumer acceptance; see the acceptance record below.

Consumers must update struct literals for `AgentMessageSent.review_recipient`,
`AgentMessageReceived.peer_review`, `SessionAgentLoaded.main`,
`SessionReplayComplete.main_agent_id`, and
`ExternalAgentMessageResult.review_recipient`. They must handle
`Event::AgentRuntimeUnavailable`, `HarnessInputMessage::UiEnsureMainAgent`, and
`UnloadSessionAgentOutcome::MainAgent`. Runtime unavailability does not unload
session membership. `PeerMessageReview::Pending` names the intended worker;
`Released` retains a `PeerMessageReviewReference` identifying main and the durable
event sequence. An acknowledgement naming main with `review_recipient` confirms
acceptance for review; it does not confirm delivery to the intended worker.
Client function signatures are unchanged.

Rebuild configured extensions and UI clients against this SDK before activation.
Compatible external rebuilds, downstream configuration and lock updates, and
activation remain separate gates. New readers accept older mainless history;
old readers cannot decode the new variants. Journal framing is unchanged.
See the [main-agent migration guide](main-agent-migration.md) for configuration
and consumer updates.
See [SPEC-session-main-agent](../specs/SPEC-session-main-agent.md).

### Published SDK 0.15.0

Protocol **15.0** adds `MessagePhase::PartialAnswer` and
`ProviderStopReason::Continue`. The published proto/client packages are **0.15.0**
with an exact client-to-proto pin; the two leaf packages remain 0.1.0.
Exhaustive enum matches must handle the new variants. A `Continue` response is
not a completed outer turn, and partial-answer text must not become a final-answer
summary. Existing journals remain readable; old binaries cannot decode newly
written enum values. There is no downgrade migration.

Rebuild configured extensions and UI clients against this SDK before activation.
Registry publication and registry-only consumer verification passed; see the
acceptance record below. The Tau flake pins compatible, independently published
peers; downstream lock updates and activation remain separate rollout gates. See the
[protocol-15 rollout checklist](protocol-15-rollout.md).

### Published SDK 0.14.0

Protocol **14.0** uses published `dpc-tau-proto` and `dpc-tau-client` **0.14.0**,
with an exact client-to-proto pin of `=0.14.0` and unchanged leaf dependencies at
0.1.0. All configured peers must rebuild together before activation; a
protocol-13 peer is rejected before configuration. SDK publication does not
install or restart any extension.

Source migration:

- Handle `ToolResultContentPart::ImageReference` separately from inline `Image`.
  Its descriptor addresses the exact prepared image, not the original artifact.
- `ToolInvocationPolicy` gains `prepared_image_storage`; use
  `..Default::default()` for ordinary initializers. `Inline` is the default.
  Only the harness may select `Artifact` for a captured invocation.
- Generic observers must remove fetchable keys, not merely image bytes. Shared
  projection helpers do this; derived `Debug` also hides the reference key.
- New readers accept legacy inline history. Old readers cannot decode new
  reference-bearing records; no downgrade migration or journal-only backup
  guarantee is provided. Physical journal framing is unchanged.

The source endpoint captures Artifact for authorized persistent image invocations
in durable sessions once scoped persistence authority is Prepared. Ephemeral,
memory-only and not-yet-prepared invocations stay Inline. Producer upload,
verified/rooted admission and provider fetch/cache are integrated; unsupported
provider routes omit historical images without fetching them. Registry-only
acceptance has passed for 0.14.0. External rebuild, downstream closure and
activation gates remain separate; see the
[prepared-image rollout checklist](prepared-image-rollout.md).

### Published SDK 0.13.0

Protocol **13.1** uses published `dpc-tau-proto` and `dpc-tau-client`
**0.13.0** package line, with unchanged leaf dependencies at 0.1.0 and an exact
client-to-proto pin of `=0.13.0`. It adds UI-only
artifact discovery enum variants and verified clipboard export to the preceding
unpublished 0.12.0 / protocol 13.0 work. It includes
authenticated delivery publishers, generic custom-event agent privacy scope,
and passive context append requests/results/facts. It replaces live first-party
shell routing with an opaque endpoint protocol. Configured extensions must
rebuild together with the harness. Journal framing is unchanged; new binaries
read legacy shell records, but older readers cannot decode new passive-append
or failure variants. Do not roll back after writing them without a compatible
reader. SDK publication does not install or activate compatible extension binaries.

Since published SDK 0.10.0 / protocol 10.2, the public API gained provider error
categories, CLI message DTOs and optional CLI-origin metadata, typed
exhausted-transient compaction failure variants, and optional original discovery
paths and unusable-local-summary failure authority. These field and enum additions require a new pre-1.0 minor SDK line.
Configured protocol-10 extensions are rejected before Configure/Ready by a
protocol-13 harness and must migrate to the actual SDK API, not merely advertise
a new wire version. The 0.13.0 archive consumer check verified protocol 13.1 and its
typed failure variants under Rust 1.91; registry-only acceptance must follow
publication before source-identifying package tags are created; this acceptance
has passed for 0.13.0.

## Protocol 16.1 release acceptance

Both packages were published on October 29, 2026 from clean source revision
`fec75e54754187cea087afb19684b2d9b6f48f61`, after locked Cargo publish
dry-runs passed verification in dependency order. Both official sparse-index
entries are unyanked. Downloaded registry archives match the index checksums.
Their Cargo VCS metadata identifies that clean revision and the respective
`crates/tau-proto` and `crates/tau-client` subdirectories.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto 0.17.0` | `1018c7ed01b361cab8adb3198da39eae751caabced258779ec99e6fb066fe5e1` |
| `dpc-tau-client 0.17.0` | `d79d99b50033c279c13f6bb42fa35a42eedbc1423c035c586abe454dd5c21061` |

The unchanged 0.1.0 leaf packages were not republished.
`./.config/selfci/check-sdk-packages.sh --registry` passed all ten consumer
tests on Rust 1.91 with an isolated Cargo home and no local SDK patches.

After acceptance, `dpc-tau-proto-v0.17.0` and `dpc-tau-client-v0.17.0` were
published at the exact source revision on Radicle and the GitHub mirror.
Both public remotes were verified. This documentation follow-up does not move
those package tags or change archive provenance.

This acceptance does not publish an application release, update external
repositories or personal configuration, activate a system, or restart services.
Wire protocol remains 16.1, and older 16.x peers remain compatible.

## Protocol 16.0 release acceptance

Both packages were published on October 28, 2026 from clean source revision
`37f7518558d230f3d0e8edf791c2b850d3d49a8f`, after locked Cargo publish
dry-runs passed verification in dependency order. Both official sparse-index
entries are unyanked. Downloaded registry archives match the index checksums.
Their Cargo VCS metadata identifies that clean revision and the respective
`crates/tau-proto` and `crates/tau-client` subdirectories.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto 0.16.0` | `09ecbaf380ca7e53330753e61c95b1b061fad6f94ec7843141ce9ec1b37309fa` |
| `dpc-tau-client 0.16.0` | `109243178a6a4b462e0ecfc7b017bc9acb9d0dc4edf0ffbb2ee82d59fcbc5406` |

The unchanged 0.1.0 leaf packages were not republished.
`./.config/selfci/check-sdk-packages.sh --registry` passed all nine consumer
tests on Rust 1.91 with an isolated Cargo home and no local SDK patches.

After acceptance, `dpc-tau-proto-v0.16.0` and `dpc-tau-client-v0.16.0` were
published at the exact source revision on Radicle and the GitHub mirror; both
public remotes were verified. This documentation follow-up does not move those
package tags or change archive provenance.

This acceptance does not publish an application release, update external
repositories or personal configuration, activate a system, restart services, or
authorize old readers to open new journal variants.

## Protocol 15.0 release acceptance

Both packages were published on October 27, 2026 from clean source revision
`a82ab5f0e11a28997e93c56dc70059c6a7c24c1f`, after locked verified Cargo
publish dry-runs and verification in dependency order. Both official sparse-index
entries are unyanked; downloaded registry archives match their checksums and
identify that clean revision and the correct crate subdirectories in Cargo VCS
metadata.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto 0.15.0` | `727c730e075f8df6542fe5a0fba1ddc16e7b7a725670a863b9ae38d8badc1c04` |
| `dpc-tau-client 0.15.0` | `37e525d9a495e4433dd847460f084914460bf5a5ffa698419114ad24fe580333` |

The unchanged 0.1.0 leaf packages were not republished. Their source still matches
`2243c6857446bd253a505ce1ba20671a445d899c`; their downloaded archives match
official unyanked index checksums and original clean provenance.
`./.config/selfci/check-sdk-packages.sh --registry` passed all seven consumer
tests on Rust 1.91 with an isolated Cargo home and no local SDK patches.

After acceptance, `dpc-tau-proto-v0.15.0` and `dpc-tau-client-v0.15.0` were
published at the exact source revision on Radicle and the GitHub mirror.
SDK publication did not advance application master. Consumers that require
source-only validation may use the GitHub URL with this exact revision; fresh
Cargo homes passed both default libgit2 and CLI locked-update checks there.
Telegram retains its own-host namespace/tag validation source.
Extensions use exact registry SDK 0.15.0 runtime dependencies, not these
validation-only source dependencies.

This acceptance does not publish an application release, activate a system,
restart services, or authorize old readers to open new journal variants.

## Protocol 14.0 release acceptance

Both packages were published on October 18, 2026 from clean source revision
`fbdf287f452db63fc387509535f5c33777f4f04e`. The approved eight-commit source stack
passed the corrected normal merge queue, and the public Radicle canonical master
was verified at that exact revision before the uploads.

Locked verified Cargo publish dry-runs passed in dependency order: proto first,
then client after proto was available from the registry. Both official sparse
index entries are unyanked. Their checksums match both the downloaded registry
archives and the preserved verified dry-run archives. Cargo VCS metadata identifies
the same clean source revision and the respective `crates/tau-proto` and
`crates/tau-client` subdirectories.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto 0.14.0` | `78980b230431a9d33f4cc58c0627dca5a28d7da0045ecc664374e4c943f68872` |
| `dpc-tau-client 0.14.0` | `5359cf5c7eb3d87a14ccdbefc792d43c6d7fa44b8d7da04caf740fec944f1499` |

The unchanged 0.1.0 leaves were checked against their official index checksums
and clean provenance at `2243c6857446bd253a505ce1ba20671a445d899c`; their Rust source
files remain unchanged. The registry-only acceptance command
`./.config/selfci/check-sdk-packages.sh --registry` passed all six consumer tests
on Rust 1.91 from a fresh isolated Cargo home, with no local SDK patches. This
includes protocol 14.0 and the actual prepared-reference/invocation-policy API,
not merely advertised version numbers.

Only after registry acceptance, the Radicle tags `dpc-tau-proto-v0.14.0` and
`dpc-tau-client-v0.14.0` were created and published at the exact package source
revision. The public seed's owner-namespaced refs were verified. The documentation
acceptance follow-up does not move those immutable package tags or change archive
provenance.

This is SDK and source publication, not an application registry/native/GitHub
release or deployment. No external extension repository, installed binary or
live state was migrated by this publication.

## Protocol 13.1 release acceptance

Both packages were published on October 14, 2026 from clean source revision
`04e2610481bfbdabfeb582d7360f8ac5797f06e9`. Locked verified Cargo publish dry-runs
passed in dependency order. The official sparse-index checksums matched the
downloaded registry archives, whose Cargo VCS metadata identifies that revision
and the respective `crates/tau-proto` and `crates/tau-client` subdirectories.

| Package | Registry archive SHA-256 |
| --- | --- |
| `dpc-tau-proto 0.13.0` | `fa5a4e4a10255474547c3a53da1d0b803332fb1a3660ffc17f7a1d541e71a035` |
| `dpc-tau-client 0.13.0` | `f09fee020a05ad7f8f8cf9ad6884c194be84fe71ae42ab2dcd43bb0e56f83b4d` |

The unchanged 0.1.0 leaf archives were checked against their official index
checksums and original clean provenance at
`2243c6857446bd253a505ce1ba20671a445d899c`.
`./.config/selfci/check-sdk-packages.sh --registry` passed all five consumer
tests on Rust 1.91 without local SDK patches. After that acceptance, the Radicle
tags `dpc-tau-proto-v0.13.0` and `dpc-tau-client-v0.13.0` were published at the
exact source revision; the public seed's owner-namespaced refs were verified.
The source passed the normal merge queue and is public on Radicle.
This is an SDK and source publication, not a new application registry/native
release or a deployment. Protocol-10 extension binaries remain incompatible;
each owning project must publish its actual migration before its Tau flake pin
or installed binary can be updated.

## Earlier package lines

Protocol **10.2** uses published `dpc-tau-proto` and `dpc-tau-client` **0.10.0**,
with their unchanged leaf dependencies at 0.1.0. Configure's default-empty
optional-secret absence metadata adds a public Rust field, so constructing it
requires a source update and a new pre-1.0 minor SDK line. Client pins exact proto
`=0.10.0`. Older protocol-10 extensions ignore the additional field and retain
their previous strict missing-reference behavior; the seven native external
projects retain SDK 0.8.0 / protocol 10.0 and existing best-effort admission.
Both packages were published on September 29, 2026 from
`009b3c3f0cc60435402ba6146d20943980f3f048`; their exact registry checksums and
clean archive provenance were verified, and a registry-only consumer passed
on Rust 1.91.

The protocol `10.1` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.9.0`; both leaf dependencies remain `0.1.0`. The optional Configure harness
revision field and papercut-history enum variants change Rust source construction
and exhaustive matching, so they require a new pre-1.0 minor SDK line.
The client pins exact proto `=0.9.0`. Both packages were published on September
27, 2026 from `4761e99c0375d0b8a4eb8046922b8f3790675398`; a registry-only
consumer passed on Rust 1.91. Protocol 10.0 extensions built with SDK 0.8.0 remain admitted with
a same-major warning and best-effort operation; they do not need the optional
10.1 papercut-history operations. Cargo source compatibility and wire admission
remain separate.

The protocol `10.0` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.8.0`; both leaf dependencies remain `0.1.0`. Workdir-driven discovery
refresh adds public DTO fields and events. A setter now waits for the harness's
installed acknowledgement, which older harnesses cannot produce. Configured
extensions must rebuild together for protocol 10; UI and cooperative peer
best-effort skew exceptions are unchanged. This SDK release is published and
accepted.

The protocol `9.0` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.7.0`; both leaf dependencies remain `0.1.0`. Directed bridge
receiver resolution adds source-incompatible public enum variants. Older
harnesses cannot answer this operation, so all configured extensions must be
rebuilt for protocol 9 before rollout, even when their receive behavior is
unchanged.

The protocol `8.1` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.6.0`, with their unchanged leaf dependencies remaining at
`dpc-tau-actions` and `dpc-tau-blocking-notify-channel` `0.1.0`. Since the
`0.5.0` release, protocol 7.3 added public context-visibility, discovery
diagnostic, and eligible-skill projection fields and types, while protocol 7.4
added optional compaction activity counts, protocol 7.5 added hosted-tool
definitions to cache-maintenance requests, protocol 8.0 separated provider
terminal reports from canonical responses and made final-status authority
mandatory, and protocol 8.1 admitted upload-only Artifact RPC for authenticated
UIs. These accumulated public field and type changes move the source API to the
new `0.6` minor line. The `0.6.0` package line was not published before these
later protocol changes, so its first registry release contains the complete
protocol 8.1 SDK.

The protocol `7.2` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.5.0`, with their unchanged leaf dependencies remaining at
`dpc-tau-actions` and `dpc-tau-blocking-notify-channel` `0.1.0`. Since the
`0.4.0` release, protocol 7.1 added typed inter-session notice policy and
notice fields, while protocol 7.2 added per-agent effort selection and
override fields. These accumulated public field and type additions change Rust
struct construction, so the source API moves to the new `0.5` minor line.

The protocol `7.0` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.4.0`, with their unchanged leaf dependencies remaining at
`dpc-tau-actions` and `dpc-tau-blocking-notify-channel` `0.1.0`. Protocol 7
adds typed sender-trust metadata to external message parties. Adding the field
changes Rust struct construction, so the source API moves to the new `0.4`
minor line. Extensions compiled for protocol 6 are rejected before
configuration and must be rebuilt or updated together with the harness.

The protocol `6.0` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.3.0`, with their unchanged leaf dependencies remaining at
`dpc-tau-actions` and `dpc-tau-blocking-notify-channel` `0.1.0`. Protocol 6
adds directed shared Artifact transfers and extends provider tool declarations
with optional provider scope. These source API changes require the new `0.3`
minor line. Extensions compiled for protocol 5 are rejected before
configuration and must be rebuilt or updated together with the harness.

The protocol `5.0` SDK release uses `dpc-tau-proto` and `dpc-tau-client`
`0.2.0`, with their unchanged leaf dependencies remaining at
`dpc-tau-actions` and `dpc-tau-blocking-notify-channel` `0.1.0`. Protocol 5
removes the obsolete delegate-progress compatibility surface and adds the
closed provider-attempt timing capture classification. Extensions and UI
clients compiled for protocol 4 are rejected before configuration and must be
rebuilt or updated together with the harness.

Cargo package versions describe Rust source API compatibility. During the
pre-1.0 series, compatible releases remain within the current `0.x` minor
line; a source-incompatible SDK API change increments that minor version.
Workspace dependencies use both a local path and an ordinary Cargo version
requirement, so local builds use sibling source while published packages
resolve the registry release.

The protocol revision is independent of every Cargo package version. A package
release does not require a protocol bump unless the harness-extension boundary
changes, and a protocol bump does not prescribe a matching package number. See
[`SPEC-extension-protocol-versioning`](../specs/SPEC-extension-protocol-versioning.md)
for admission behavior and the protocol boundary.

This mapping does not describe or promise journal physical-format
compatibility.

## Protocol 10.0 release acceptance

The package readiness check verifies the complete SDK archive set:

```console
./.config/selfci/check-sdk-packages.sh --registry
```

The protocol `10.0` SDK release is published and accepted. Registry
`dpc-tau-proto` and `dpc-tau-client` `0.8.0` both come from source revision
`cd852ff26dcdad8027aea0bc2fd396c1ca61f9fb`; the client requires exact proto
`=0.8.0`. The registry-only SDK consumer check passes under the supported Rust
1.91 environment and verifies protocol 10.0 without local patches. The
`dpc-tau-proto-v0.8.0` and `dpc-tau-client-v0.8.0` Radicle tags both resolve to
that source revision.

The accepted registry archive SHA-256 values are
`1c01022ecd4ec9f8f117d346f5a60fd4c46747671a64bbfaf5781b8177f11bdd`
for proto and
`2788dd292eb94c457cc672494df79d46515a92a464cae7f9d5c86634f41bdf6c`
for client. Both registry archives' Cargo VCS metadata identifies the same
source revision and the expected package subdirectory.

## Protocol 9.0 release acceptance

The package readiness check verifies the complete SDK archive set:

```console
./.config/selfci/check-sdk-packages.sh
```

The check creates all four package archives, inspects their normalized
manifests, and builds a small consumer outside the workspace against the exact
archives. Its consumer uses temporary Cargo patches unless `--registry` is
selected.

The protocol `9.0` SDK release is published and accepted. Registry
`dpc-tau-proto` and `dpc-tau-client` `0.7.0` both come from source revision
`51bee43399254519e1c86164aa9301713b9f8cd3`; the client requires exact proto
`=0.7.0`. The registry-only SDK consumer check passes under the supported Rust
1.91 environment and verifies protocol 9.0 without local patches. The
`dpc-tau-proto-v0.7.0` and `dpc-tau-client-v0.7.0` Radicle tags both resolve to
that source revision.

The accepted registry archive SHA-256 values are
`7211c62006283b33aa230bd95df8d29dc0f696727474cab029c800cc016bfc0a`
for proto and
`c004113aa616b701588e3b004dbb74d7781ab51f5c240780e43b05e59cf42fad`
for client.

## Protocol 8.1 release acceptance

The package readiness check verifies the complete SDK archive set:

```console
./.config/selfci/check-sdk-packages.sh
```

The check creates all four package archives, inspects their normalized
manifests, and builds a small consumer outside the workspace against the exact
archives. Its consumer uses temporary Cargo patches unless `--registry` is
selected.

The protocol `8.1` SDK release is published and accepted. Registry
`dpc-tau-proto` and `dpc-tau-client` `0.6.0` both come from source revision
`24def4156c132074912e86ad94f53b82ce871933`; the client requires exact proto
`=0.6.0`. The registry-only SDK consumer check passes under the supported Rust
1.91 environment and verifies protocol 8.1 without local patches. The
`dpc-tau-proto-v0.6.0` and `dpc-tau-client-v0.6.0` Radicle tags both resolve to
that source revision.

The accepted registry archive SHA-256 values are
`5f4bf56b5e0990944f4dd05228aa20122ce996d22f74c247ab83e6cb7cf596c7`
for proto and
`b373bc6b4d94d70fb60c568325c098daf7886dd2627d1fd1287a9031dcfa5ccf`
for client.
