# SPEC-internal-prompt-submit-requests: Internal prompt submission

## Record justification

Internal prompt submission spans protocol durability defaults, generic peer
authority/interception, extension activation, exact-generation ownership,
harness prompt validation and queueing, transcript facts, and the timer producer.
No component-local artifact can describe the complete contract.

This specification implements the `extension.internal_prompt_submit_request`
part of the request row in
[SPEC-peer-event-publication](SPEC-peer-event-publication.md).
`agent.start_request` remains a separate migration slice.

## Authority and commit

Every authenticated configured extension entry kind, including configured Core,
may author `extension.internal_prompt_submit_request` without a capability.
Unconfigured and socket peers have no authority. Generic Emit captures the
stable configured publisher, exact run-local `ConnectionId`, instance id, and
kind before ordinary same-name interception.

Drop produces no downstream effect. Replacement repeats structural and
authority admission and preserves whether the request is a timer firing.
After commit, the consumer revalidates the complete live
connection generation. A stale generation's request remains observable but
cannot submit a prompt for a successor or disconnected extension.

## Validation and prompt effects

The committed request names a loaded agent, typed Notice or Data content, and an
optional submitter correlation `ctx_id`. Notice contains configured reminders
or operational instructions and is System; Data contains a semantic message and
is ToolData. Descriptive notice roles and body syntax do not select authority.
It also carries optional typed
activation provenance: absent or `internal_prompt` classifies ordinary internal
prompt work, while `timer` classifies the resulting content-free queued
activation as a timer. This field grants no authority beyond the existing
configured-local-extension admission. The downstream consumer preserves the
existing loaded-agent and session-route validation. An invalid target remains
a committed observation, produces the existing harness rejection diagnostic,
and creates no prompt fact.

An accepted request enters the ordinary per-agent prompt queue with its
producer-selected content distinction retained in typed authority spans.
It has no user-message class and does not update latest-user-interaction
metadata. The harness publishes canonical `agent.prompt_submitted` or
`agent.prompt_steered` facts through the existing prompt path; steering retains
the request's `ctx_id`. The harness stamps those facts with the authenticated
configured extension name as `PromptSubmissionSource::Extension`; it never
trusts extension-supplied provenance. CLI presentation renders that source once
as an attributed message block, while typed `HarnessInternal` prompt facts use
the default-off `show_internal_prompts` diagnostic setting. Legacy provenance
remains hidden. Model projection uses the registered `timer_fired` frame for
typed timer activations and `extension_output` otherwise. Both frames identify
the authenticated publisher and preserve the content's authority on replay.

Canonical submitted and steered facts can retain the original
`InternalPromptContent` for display and optional audio delivery. This metadata
does not replace canonical model text, authenticated provenance, or authority
spans. Interception preserves the metadata while canonical text is unchanged
and clears it when text is replaced. UI consumers use the semantic body without
parsing notice tags, including literal markup in Data. Historical facts and
rewritten prompts without metadata use the existing text fallback. Timer
coalescing and scheduling are unchanged.

The request is operational traffic, not an extension-lifecycle activation
declaration. Its typed provenance also classifies the harness-authored
`agent.activation_queued` observation. Pre-Ready requests remain behind the
extension activation barrier and execute only after the source reaches Ready
and earlier ordered activation work settles.

## Captured conversational turn

A configured extension can submit the ordered participant messages from one
captured conversational turn as Data. The harness queues the turn as one entry
and makes one scheduling decision for it. At the first eligible cut for idle
dispatch or active continuation, the harness puts the parts in model context as
ordered, separate `message` envelopes within one authenticated `extension_output`.
It omits the fallback utterance from model context. The CLI displays one row per
part, preserving attribution and the original message bodies. Submitted and
steered facts preserve the part boundaries through replay. Timer provenance is
invalid on captured turns.

## Transcript audio

A configured extension can attach one unpinned `AudioReference` to ordinary Data
or to the whole captured turn. Notices and timer firings do not support audio.
Use the complete descriptor of a known audio blob (1 byte through 8 MiB).
The attachment needs no extra activation, read grant, discovery access, or tool
call.
Interceptors and subscribers receive the transcript without the descriptor.
Replacing the request transcript or target drops the attachment, as does
rewriting canonical prompt text.

The canonical prompt fact retains the descriptor. When Tau replays ordinary
history, it can send the original recording, including embedded metadata, to a
compatible provider even after a model switch. The harness adds the reference
to the same ToolData message only if the provider supports protocol 29.52 or
later and the model has the `tools:audio-results` tag. Other routes use the
existing audio omission fallback.
The built-in provider omits missing blobs and stops submission if an integrity
check or transfer fails, or if the media exceeds its aggregate budget.

## Delivery advice

Optional `delivery_delay` is measured from receipt of the complete decoded frame,
not commit, Ready, or queue insertion. The captured receipt survives interception,
extension activation deferral, and prompt publication retries. Omitted advice and
exact `Duration::MAX` are pull-only for this internal-notice source. Every other
duration replaces the default; zero is due immediately. Finite clock overflow
rejects prompt admission rather than granting passive delivery or wrapping a
deadline. Notice versus Data authority and timer provenance do not grant activation.

The existing prompt queue holds delayed and passive context. Once independently
authorized work reaches a writable cut, it includes eligible queued prompts
regardless of their individual deadlines. Native continuations keep their existing
activation reasons and frozen recovery cuts. Canonical prompt facts record
pull-only occurrences with `inference_activation=false`, so cold replay does not
activate them. Uncovered finite canonical occurrences recover immediately under
the existing restart rule; transient unmaterialized requests have no new durability.

## Persistence and first-party producer

The raw request defaults to `persist=false` and is unconditionally excluded from semantic
agent, session, and restore journals for either caller-supplied
`Emit.persist` value. It has no cold replay or current-state synthesis.
Harness-owned prompt facts keep their existing transcript classifications.
`tau-ext-utils` sends timer wake notices with `persist=false`, explicit
`timer` provenance, and zero delivery delay. The timer schedule owns the
pre-firing delay; receipt of the fired reminder makes it due. Replay does not
resubmit a request or alter timer recovery.

The configured-local-extension boundary is documented in
[`SECURITY.md`](../SECURITY.md). Unrelated authority-matrix rows remain outside
this specification.

New or reframed free-form payloads in the shared generic user-role text carrier follow [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes).
