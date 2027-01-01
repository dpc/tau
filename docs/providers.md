# Providers

## Sign in with ChatGPT: public plan-sharing route

Use `tau provider add chatgpt-plan` for the public **Continue with ChatGPT**
flow. This is a separate provider from `chatgpt` (legacy Codex) and `responses`
(generic API-key inference). It never imports Codex credentials, changes an
existing provider's transport, or falls back to API billing.

Setup starts a real `127.0.0.1` callback listener and prints the authorization
URL. Open it in a browser on the same machine. Tau verifies state, PKCE, the
issued client registration, and the ID token's signature, issuer, audience,
expiry and nonce. The separate `chatgpt.tokens.use.direct` granted scope is
required for catalog/inference access. Select one model from that account's
ordered catalog. If the catalog omits a context limit, setup requires you to
supply it; Tau does not guess it from the model name. The profile is a setup-time
snapshot, so restart after changing model settings.
Validated registration is saved before catalog retrieval or model selection;
failure or cancelation of those steps does not discard the issued client.
This route requires a persistent `--state` or `--config` profile and does not
support `--output -`.

Each provider name selects one account/workspace registration. Add another name
for another account; ordinary model selection chooses between them. `tau
provider login NAME` reauthorizes the saved issued client and verifies the same
subject before replacing credentials, without changing settings. `tau provider
logout NAME` attempts remote refresh-token revocation, clears local tokens, and
retains the account/client mapping for later login. If remote revocation is not
confirmed, Tau says so; disconnect the app in ChatGPT Settings if necessary.
`remove` instead deletes the local profile and credential record.

If sign-in succeeds without plan permission, add retains the disabled
registration without publishing models. Repeat `tau provider add chatgpt-plan`
with that same name to request permission and choose a model. The saved
registration is reused rather than silently allocating another client. A stable
opaque host identifier lives in the provider extension's non-secret state;
tokens and verified identity live only in its separate `chatgpt_plan` Secret
slot (`chatgpt-plan.json`).
An identity-only grant without offline access is retained even when no refresh
token is issued; it cannot authorize plan inference.

Before inference, an expiring access token is renewed using its issued client
ID and the public API resource. A per-credential OS lock coordinates refresh
across processes sharing the same instance/Secret scope; read, exchange and
publication happen while holding it. Waiting is bounded and cancelable. Once
exchange starts, the retained worker saves the replacement even if its prompt
is canceled. CAS prevents a stale worker from overwriting a competing removal.
A process crash releases the lock, but cannot prove whether an unsaved refresh
was consumed: the next owner reloads and lets the server validate the saved
token. A terminal refresh rejection clears tokens, retaining registration;
an ambiguous failure preserves credentials and suppresses that generation in
the running process. Sign in again to recover; there is no exactly-once claim.

Inference uses only public `/v1/responses` over HTTP/SSE, `store:false`,
`stream:true`, and complete local history. Local Function tools appear in a
developer `additional_tools` input item. System-role history becomes developer
history; admitted opaque replay keeps its exact JSON. This initial adapter
supports text, reasoning and local Function tools, not hosted/custom tools,
image/file inputs, private Codex image generation, WebSocket continuation, or
native provider compaction. Standalone compaction uses Tau's local-summary
route. Unsupported output-limit, cache-retention and sampling controls are not
sent.

Only `response.completed` succeeds. Incomplete responses, streamed failures,
`response.done`, `[DONE]` and premature EOF do not count as successful inference.
**This provider does not automatically replay failed inference requests.**
Explicit later user requests remain possible. This differs from the existing
providers' retry scheduler; token renewal before inference is not an inference
replay. Tau neither switches accounts nor silently chooses another billing path.
ChatGPT plan/account/workspace policy and shared usage limits still apply;
catalog visibility is not proof of entitlement or unlimited usage. Review usage
and any separately enabled credits in ChatGPT Settings → Usage.

The implementation follows OpenAI's [registration and sign-in](https://developers.openai.com/siwc/token-sharing-open-source/sign-in),
[accounts and sessions](https://developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions),
[models and inference](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference)
and [preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations),
checked October 2, 2026. Validation is offline and loopback-only; no live account
sign-in, subscription entitlement or live inference has been verified.

## Native Grok

`tau provider add grok` runs device authorization with the public xAI issuer,
validates the userinfo subject, and discovers a model snapshot. The default
public CLI client ID is `b1a00492-073a-47ea-816f-4c329264a828`; setup accepts an
override. General third-party reuse policy and entitlement across accounts have
not been independently verified. Offline coverage is supplemented by a live
native compaction trial described below; it is not general subscription or
inference qualification.

The `grok` profile uses fixed public xAI Responses/SSE, not ChatGPT credentials,
private CLI proxy headers, cookies, or an API-key fallback. Credentials live in
the extension's separate `grok_oauth` Secret slot (`grok-oauth.json`).
`tau provider login NAME` renews credentials without changing settings;
`tau provider logout NAME` deletes only that native Grok Secret, without remote
revocation. Rename retains the stable credential identity; remove deletes the
profile and its selected credential.

Setup intersects the general and language catalogs by exact canonical ID,
requires explicit text input/output and a known positive context, and preserves
aliases and advertised reasoning selectors. Unknown contexts are skipped.
Model discovery runs only at setup: update the profile and restart for catalog
changes. Catalog visibility is not entitlement. Published API prices are not
subscription billing; tiered long-context prices remain unknown rather than
being flattened. No free/unlimited usage, Fast route, quota or extra-usage
protection is claimed.

Function tools default on only for the audited exact `grok-4.7` route and its
discovered aliases; configure other verified routes explicitly. Native
tool-result images require explicit `native_tool_images: true` together with
`image_input` and `function_tools`; public-route acceptance has not been
credential-verified. Unsupported or over-budget tool images become explicit
textual omissions. Hosted tools are unsupported. Standalone Grok compaction
uses xAI's opaque `/v1/responses/compact` endpoint and replaces the selected
prefix with its single unmodified compaction item. The current system
instruction is included in every compact input: before history initially,
or immediately after the prior opaque item when re-compacting, even if the
instruction changed. Subsequent inference sends its current instruction
separately. Tau does not retry an ambiguous compact attempt or
fall back to a second paid summary call. On September 27, 2026, one account's
`grok-4.7` trial returned two HTTP 200 native compaction responses containing
encrypted items, including a recompaction with a prior opaque item. Debug events
showed installation of both replacements. This establishes acceptance for that
trial, not all-account entitlement, semantic fidelity, subsequent inference,
or durable restart/replay verification. Endpoint rejection installs no replacement.

Expired credentials and one exact HTTP 401 enter process-local single-flight
refresh with Secret CAS and authoritative reload. Omitted rotation metadata is
preserved. Failed generations require fresh login; 403 and provider error text
do not trigger forced refresh. Concurrent processes can still exchange the same
refresh token, and a crash or lost response before saving can require login.
There is no global lock, durable refresh claim or exactly-once exchange guarantee.
Cancellation drops the inference waiter, not publication of a received rotation.
Automatic retries retain the original validated subject and client registration;
rotated bearers are accepted, but switching accounts requires explicit readmission.
If preserved expiry leaves a saved replacement expired, Tau requires login rather
than repeatedly exchanging that generation.

Exact incomplete reasons `max_prompt_tokens` and `max_time_limit` terminate
without retry or overflow recovery. Validated assistant prose, usage and response
ID survive; tool calls, reasoning and opaque output do not.

## Compaction

Native Codex standalone compaction shows sampled N/? activity counts from
validated compacting notifications, not percentages or upstream sequence numbers.
Only canonical transaction success turns an observed count into N/N. Other
backends can supply optional current/total counts in consistent units; omission
retains generic activity. These updates contain no compaction content and are
not persisted.

Native Codex and local-summary standalone compaction retain pre-output transport
failures in the shared scheduler across five-attempt bursts, with longer capped
backoffs between bursts. Other transient failures exhaust at the fifth total
attempt. Terminal failures pause ordinary inference until explicit `:compact` or
authorized `agent_compact` recovery; fresh inference terminals, queue polling,
ingress, and restart do not rearm them. Stream failures after accepted semantic
output and historical unclassified failures still require explicit recovery.
A clean local-summary completion with only reasoning or empty text instead
retries a smaller complete prefix, up to four extra unusable-summary-authorized
successors. This allowance survives mixed
capacity/length chains and restart; it is separate from transport retries, not
a five-paid-call total. Exhaustion requires explicit recovery. Draft reasoning
stays private. The rule covers Chat Completions, public Responses, and Codex's
local fallback, not native opaque compaction or malformed/tool-bearing output.

Codex checks the actual outgoing WebSocket JSON against a conservative
16,000,000-byte limit before sending it. A fitting chained delta remains usable.
Codex checks an oversized full fallback separately. A local size rejection or peer
1009 close never authorizes retrying the unchanged request. Without semantic
output, the harness can use the existing smaller-prefix compaction recovery. The
CLI groups repeated retreats under one warning:
“Compaction input too large; retrying with a smaller prefix.”

After success, ordinary inference resumes with the replacement and untouched
suffix. A fresh capacity rejection can compact again. Automatic recursion stops
only if the preceding replacement grew in ordinary-input encoded bytes and
compaction is needed again; the harness retains a usable result despite growth.
Equality remains eligible. Byte size never substitutes for token usage or
establishes a token threshold.
Grok's unary native compactor uses the same burst scheduler for proven
request/body transport and absolute-deadline failures before
accepting its complete opaque item. Unknown HTTP/status/output failures remain
terminal; native failure never selects a different paid summary implementation.
The CLI labels compact request input separately from the transaction-owned
continuation's full context size; a preserved suffix makes a reduction ratio
between those values misleading.

Native Codex compaction tolerates unknown identity/ordering-only notifications
in compaction/notification namespaces. Unsupported output, payload-bearing
events, errors, and ambiguous lifecycle changes still fail closed. Normal
provider logs record bounded sanitized unknown types, phase, and disposition
under `compact_shape_validation`; repeated kinds are suppressed and distinct
kinds are capped per wire dispatch. Exact material remains in opted-in private
`received_response` captures, not normal logs or UI.

## Declaration-only inspection

`tau dev preview-declarations` collects config-derived declarations from opted-in
extensions without constructing a harness, reading extension state or resolving
credentials. The built-in provider returns candidate model metadata from
config-owned profiles only; state-owned profiles are explicitly omitted and
runtime availability remains unverified. Provider results are therefore partial
and produce a nonzero exit. Existing effective `print-tools`, `print-prompt`, and
`print-skills` commands retain their ordinary initialization and side effects.

Canonical context-window rejection is reported as a typed terminal provider
failure. The harness, not the adapter, decides whether an ordinary no-output
inference may receive one standalone-compaction recovery; provider-authored
recovery-disposition fields are ignored.

A provider is a normal Tau extension that exposes models and executes prompts.
The harness does not own provider-specific LLM execution; provider extensions are the model executors.

## Prompt-cache prefix stability

For ordinary ChatGPT/Codex, public Responses and Chat Completions (including
OpenRouter) inference and standalone compaction,
`cache_diagnostics: "metadata"` is the
default in provider profiles; `"off"` disables only scalar cache observations
after restart. Exact request/response capture remains default-on for durable
activity. Scalar capture uses existing private storage and diagnostic retention
and does not alter prompts, provider traffic, retries or accounting. Other
adapters and per-item attribution are not yet supported. See
[Private runtime metadata](agent-cache.md#private-runtime-metadata).

## Exact Codex response diagnostics

Codex partial answers remain visible as answer text and retain their
`partial_answer` phase in saved history. A phase alone does not finish the turn
or request another response. When a completed response explicitly says
`end_turn=false`, Tau continues the same turn without fabricating user or tool
input. Tool calls still use the normal tool workflow.

Tau accounts for each response separately and allows 16 additional no-tool samplings
per turn; another nonterminal result stops with a visible limit error while
keeping its answer text and usage. Cancellation stops this work, and a restart
does not repeat a response whose dispatch checkpoint already committed. Protocol
15 requires compatible rebuilds of the harness, UI, and extension binaries.

Codex WebSocket attempts, including native standalone compaction, retain received
text **before** JSON decoding and compact-shape validation. Look in the existing
private `debug/provider-requests/<provider-instance>/*-websocket-response.json.zst`
files for `record_kind: "received_response"`. The separate
`provider_response_finished` record describes Tau's terminal projection; it is not
the original received stream. Match the prompt, `logical_attempt`,
`wire_dispatch_index`, and optional `attempt_id` to the request and scalar records.

`raw_events` holds original text messages, not reserialized JSON. Each dispatch
retains up to 1 MiB / 4,096 whole prefix messages. Once that prefix fills,
`prefix_truncated` marks the gap and `last_received_event` retains the latest
message (up to 1 MiB), including the event rejected by decoding or validation.
Its one-based `last_received_event_index` and `last_event_truncated` disambiguate
that evidence. Internal error detail is bounded to 16 KiB and marks truncation.
`decode_error` retains the original JSON parser error.

`accepted_terminal` describes this transport parser's result, not harness
publication or successful compaction installation. `capture_complete` requires
an accepted terminal and no truncated prefix. Failed/canceled attempts retain only
the text actually consumed before returning: Tau does not drain unseen backend
output for diagnostics. Upgrade failures, rejected binary/oversized frames, and
unread queued messages have no raw text here. Prewarm does not acquire
this live-response capture.

These files can contain full provider payloads and must stay private. They use
the existing exact-capture setting, owner-only storage and diagnostic retention.
Overflow, queue pressure, write failure, timestamp collision or process exit can
omit evidence without changing the provider result. Nothing here retries or fixes
an incompatible backend response. Extension warnings identify JSON-decode errors
and the precise native compact validation branch; raw payloads stay in captures.

## Provider attempt timing diagnostics

Eligible durable prompts produce one bounded scalar timing record for each
finite Codex, public Responses, or Chat Completions attempt. The record uses the
same default exact-capture selection, authenticated best-effort worker, private
session directory, and diagnostic retention as request and response captures:

```text
<session>/debug/provider-requests/<provider-instance>/
  <timestamp>-<agent-prompt-id>-provider-attempt-timing.json.zst
```

`tau.provider_attempt_timing` schema version 2 and metric-definition version 1
measure provider-process monotonic microseconds. They do not measure remote
request acceptance, inference start, individual token timing, server routing or
queue time, network-only latency, or canonical harness publication. A missing
record or nullable milestone means it was not observed; it never means zero.
True zero values remain zero.
The offline inspector accepts both schema versions 1 and 2; version 2 adds
observations without changing the meanings of version-1 fields.

The common fields are:

- `attempt_total`: adapter attempt entry through the timing snapshot taken after
  outcome and existing diagnostic finalization, immediately before constructing
  this timing record; it excludes its own JSON construction, queue submission,
  and the final return instructions;
- `prepare`: lowering plus serialization, without claiming a complete exclusive
  subtotal;
- `pool_wait`, `connect_upgrade`, `enqueue_or_send`, and `decode_total`: totals
  around existing adapter-owned boundaries;
- `attempt_to_final_dispatch`: attempt entry to the final attempted enqueue/send,
  null if dispatch was never attempted;
- `final_dispatch_to_first_owner_dequeued_input`: first body chunk or WebSocket
  message dequeued by the current owner, including local buffering;
- `final_dispatch_to_first_associated_event`: first decoded event the adapter can
  associate with the final dispatch;
- optional first text, reasoning, and actionable-item milestones where the
  adapter already has a cheap classifier;
- `final_dispatch_to_first_semantic`: existing provider-stream semantic
  qualification;
- `final_dispatch_to_terminal` and `terminal_to_return`: provider terminal
  recognition and remaining work through that same pre-timing-capture snapshot.

Codex additionally records these optional boundaries in version 2:

- `final_dispatch_to_first_observed_text_message_read` and
  `first_observed_text_message_read_to_owner_dequeue`: the first complete
  Tungstenite **text message** observed within the selected owner after dispatch,
  plus that same message's delay through channel admission and owner scheduling.
  This is not a frame, first socket byte, or proof of current-response association;
- `final_dispatch_to_first_observed_associated_message_read` and
  `first_observed_associated_message_read_to_association`: the corresponding paired
  read and read-to-association times for the first observed message that
  passes the existing `response.*` classifier. The latter includes buffering,
  callbacks, recording, decoding and validation before classification, not just
  JSON CPU time. The classifier does not prove response-ID correlation;
- `final_dispatch_to_first_decoded_payload`: successful JSON payload decoding
  before semantic application, including unrelated or subsequently rejected
  payloads. Malformed JSON does not qualify;
- `tool_produced`: whether successful, uncanceled ordinary Codex terminal output
  materializes a callable Tau tool item. Failed/canceled attempts remain null.
  The existing actionable-item milestone means an accepted completed function or
  custom-tool item, **not execution of that tool or its result**.

An owner generation gates reader timestamps and prevents queued prior-owner
samples from becoming current-owner measurements. Tau rejects samples from before
dispatch rather than clamping them to zero. The reader collects owner-local timing
only while the gate is active and reads no extra messages for these measurements.
The owner deactivates the gate on success, error, or cancellation. A concurrent
exit invalidates a sampled timestamp. A later eligible message may
provide the first observed read. The existing first-owner-dequeue and
first-associated-event fields keep their original, potentially different
message boundaries.

Distinct DNS, TCP-connect, and TLS-handshake timings remain unavailable:
the current reqwest upgrade API owns their combined execution. Its TLS metadata
describes certificates, and its connector layer spans combined connection work;
neither provides these substage timestamps. `connect_upgrade` still includes the
combined connection/HTTP upgrade, not TLS alone. The upgraded Tungstenite API
does not expose correlated first response bytes or individual text frames.
Region and upstream server queue/engine time are unknown and are not inferred
from addresses, latency, or model names. These unavailable boundaries have no
fabricated scalar fields.

Transparent repair replaces the response-relative origin with the final wire
dispatch while preserving dispatch count, connection state, and repair reason.
The record is capped at 8 KiB before shared queue admission. Queue saturation,
worker failure, process exit, and retention cleanup may omit it, and the extra
record competes with exact captures under the existing FIFO admission policy.
The local attempt record closes when the owner returns. It excludes idle-tail messages.

For direct owner-private inspection:

```console
zstdcat -- *-provider-attempt-timing.json.zst |
  jq -c '{provider,attempt,timings_us,counts,coverage,facts}'
```

Model, profile, prompt, attempt, usage, and workload fields remain private.
Compare like model, transport, operation, settings, reuse state, and workload;
keep repaired, failed, and canceled attempts separate.

Tau keeps each backend's provider-visible request meaning stable whenever only
local prompt correlation changes or a newest conversation turn is appended.
System/developer authority, ordered history, full tool definitions and schemas,
and supported reasoning/thinking settings remain unchanged; new context follows
the preceding history. When an existing backend accepts `tool_choice: "none"`,
standalone compaction and general callers retain the full tool-definition list
and use that selector rather than removing definitions solely to disable calls.
Non-tool extension side queries are the deliberate exception: they use `none`
and remove ordinary and hosted logical web definitions so provider-hosted search
cannot leak side-query text or incur cost. Other definitions may remain for
cache structure, but the provider cannot invoke them.

This improves cache eligibility only; each provider controls matching,
breakpoints, residency, and hits. Model identity, system/developer
instructions, tool order or schema, reasoning/thinking configuration, image
details, and provider-specific extra request fields remain provider-visible and
may affect matching when they change. Generic backends replay their complete
semantic transcript. Only private Responses stale-anchor repair can replace
suffix chaining with full replay, and it does so only after its exact upstream
anchor proof fails. Tau does not add cache keepalive requests, scheduling, or
cache persistence to obtain a hit.

## Codex WebSocket request byte differences

With private provider request capture enabled, Codex can write a
`*-websocket-request-difference.json.zst` diagnostic to the same private debug
directory. Codex compares the application text of consecutive successful sends
on the same socket in the same session.

The diagnostic records both harness request IDs and the zero-based offset of
the first differing byte. It shows up to three bytes in hex from that offset
on each side. An empty string means that side ended at the offset.

Treat the hex samples as sensitive: they come from the original wire text,
not the redacted request capture. The offset marks a byte difference, not a
provider cache boundary.

## Codex provider-reported timing

For ordinary Codex WebSocket inference in an eligible durable session, Tau may
write separate `*-codex-reported-timing.json.zst` files in the same private debug
directory as local attempt timing, with the same FIFO admission and retention.
Each file uses schema `tau.codex_reported_timing`, version 1, and records
`logical_attempt`, `wire_dispatch` (both one-based), and the provider's
`timing_scope` (`logical_turn`). The filename names the prompt whose accepted
terminal response ID matched `timing_metrics.response_id` on that socket dispatch.
Tau does not write the response ID to the report. The match does not attribute
the entire logical turn to that prompt or to a Tau outer turn.

`provider_reported` contains only these provider scalars:

- `pre_inference_ms`, `engine_queue_max_ms`, `first_sampled_message_ttft_ms`,
  and `client_tool_pause_total_ms`: durations in milliseconds;
- `total_turn_time_s`: duration in seconds;
- `num_engine_calls`: an unsigned integer count.

Tau records absent values, null values, and negative durations as null. It may
drop invalid reports. Codex supplies these values; they are neither local Tau
measurements nor token usage. Do not sum overlapping fields or repeated reports.
The cache inspector ignores these reports. For each dispatch, Tau attempts to
submit the exact response capture before submitting any timing reports. It
submits at most four timing reports per dispatch. Those reports compete with
other captures for space in the shared FIFO. Exact capture contents and
retention stay the same.

The reader can offer text it has already read to a bounded worker before
forwarding the text unchanged. The worker can match a report that arrives before
terminal publication. Tau uses no second receive loop, extra read, or completion
grace period. A full one-message semantic lane can block later reads, leaving
the rest of the tail unobserved.

Tau selects each eligible dispatch on its own; a subsequent prompt, compaction,
or prewarm does not inherit selection. The process admits at most 256 binding
windows and 32 outstanding candidates, each up to 64 KiB (2 MiB raw total).
Only scalars can wait for an unpublished binding, for up to five seconds from
observation. Tau may omit a file if the report is unmatched, oversized, or
expired, or if diagnostic admission is overloaded. A missing report tells you neither
that latency was zero nor that the provider did no work.

## Proxy and certificate policy

For TCP routes, built-in provider networking snapshots `http_proxy`/`HTTP_PROXY`,
`https_proxy`/`HTTPS_PROXY`, `all_proxy`/`ALL_PROXY`, and
`no_proxy`/`NO_PROXY` when the provider process starts. Lowercase variables
take precedence. HTTP and WebSocket targets use the HTTP proxy class; HTTPS
and secure WebSocket targets use the HTTPS class, with `ALL_PROXY` as fallback.
Restart Tau after changing these values.

The [optional Chat Completions Unix-socket route](#local-chat-completions-over-a-unix-socket)
does not use environment proxy or certificate settings.

`NO_PROXY` is the only direct-route bypass. Once a proxy is selected, proxy
DNS, connection, TLS, authentication, tunneling, timeout, or upgrade failure
does not fall back to a direct connection. HTTP and HTTPS proxy URLs with
percent-encoded Basic credentials are supported. SOCKS, PAC/WPAD, desktop proxy
discovery, integrated authentication, and redirects are unsupported.

The release acceptance suite proves HTTP through HTTP and HTTPS proxies, HTTPS
through HTTP and HTTPS proxies, WS through an HTTP proxy, and WSS through HTTP
and HTTPS proxies. Secure targets through HTTPS proxies cover proxy TLS,
authenticated `CONNECT`, target TLS, and the target request or WebSocket upgrade
as distinct wire layers.

For HTTPS/WSS, reqwest owns the proxy `CONNECT` exchange. Its public API does not
expose a tunnel rejection's status. Tau therefore reports a hidden CONNECT 407
as a redacted proxy-route transport failure, not as proven proxy authentication;
this can use the shorter transport retry cadence. Plain HTTP/WS proxy 407
responses remain specifically classified. Tau never guesses from dependency
error text, and the no-direct-fallback guarantee is unchanged.

TLS always uses the operating system verifier. `TAU_PROVIDER_CA_BUNDLE` may
name a bounded certificate-only PEM bundle that adds corporate trust without
replacing platform trust. The bundle is captured at startup. Plain HTTP or WS
is visible to the selected proxy; use HTTPS/WSS when the proxy must not observe
provider credentials or content.

## Core meaning

- **provider**: a configured runtime instance that can expose and execute one or more models
- **model**: a selectable model exposed by a provider
- **role**: a harness-owned named default that points at a model plus optional model parameters

## Core responsibilities

Provider extensions own provider-specific work:

- auth and runtime state
- model availability snapshots
- request execution
- response streaming
- provider protocol details

The harness owns orchestration:

- sessions and prompt assembly
- role selection and resolving the selected role to a provider model
- mapping `ModelId` to the provider extension that published it
- direct prompt routing
- Tau tool routing and the tool-call follow-up loop
- harness/UI state such as selected role, resolved model, and available roles

The UI should stay dumb: it consumes harness/provider events and asks the harness to change role state.

## Model publication and routing

One extension may publish multiple models.
One model carries provider identity in its `ModelId`.

```rust
extension -> models
```

Example:

```rust
ModelId::new("chatgpt", "gpt-5.6-sol")
ModelId::new("chatgpt", "gpt-5.3-codex")
```

The provider extension publishes transient `provider.models_declared` replacement
declarations after Secret hydration. A snapshot includes only routes with valid
local configuration and locally usable credential material; missing or malformed
credentials omit their routes. Later observed credential changes publish a complete
replacement snapshot. Local usability does not guarantee remote authentication.
After ordinary interception
and commit, the harness publishes protected canonical `provider.models_updated`
current state and updates routing/availability projections. The declaration
payload contains the proposed model list. The canonical payload adds
`publisher_extension_id`, the stable configured provider whose complete current
state it replaces; an empty list withdraws that provider's models. Replay exposes
one canonical snapshot per active provider, including empty snapshots. Model lists
carry metadata, not just IDs:

The harness validates every proposed model independently. A malformed entry is
omitted from the accepted snapshot and produces a structured
`provider.model_declaration_diagnostic`; valid siblings remain unchanged. Tau
rejects zero context windows or model output capabilities, standalone-only
metadata without effective standalone support, zero standalone thresholds, and
standalone thresholds larger than the route's effective
legal input limit. Diagnostics distinguish thresholds above the total window
from those above only a separate input maximum. Effective support is
`supports_standalone_compaction || standalone_compaction_generation_negative`;
generation-negative routes keep their standalone metadata. Reasoning mappings
must be non-empty, start at `0.0`, keep thresholds within `0.0..=1.0`, and
strictly increase both thresholds and native levels. A non-first threshold must
be below `1.0`, because inward ownership would make a higher band starting at
`1.0` unreachable. Tau does not strip or default invalid fields. At an exact cut
point at or below `0.5`, the higher band owns the value; above `0.5`, the
preceding lower band owns it.

```rust
struct ProviderModelInfo {
    id: ModelId,
    display_name: Option<String>,
    tags: Vec<ModelTag>,
    supported_tool_types: Vec<ToolType>,
    input_modalities: Vec<InputModality>,
    tool_result_modalities: Vec<InputModality>,
    supports_parallel_tool_calls: bool,
    default_affinity: i32,
    context_window: TokenCount,
    max_input_tokens: Option<TokenCount>,
    max_output_tokens: Option<TokenCount>,
    efforts: ReasoningEffortCapability,
    verbosities: Vec<Verbosity>,
    thinking_summaries: Vec<ThinkingSummary>,
    supports_compaction: bool,
    supports_standalone_compaction: bool,
    standalone_compaction_generation_negative: bool,
    standalone_compaction_threshold: Option<TokenCount>,
    cache_policy: Option<ProviderCachePolicy>,
    est_uncached_input_cost_1m_usd: Option<EstimatedUsdPerMillion>,
    est_cached_input_cost_1m_usd: Option<EstimatedUsdPerMillion>,
    est_cache_write_input_cost_1m_usd: Option<EstimatedUsdPerMillion>,
    est_output_cost_1m_usd: Option<EstimatedUsdPerMillion>,
    est_cache_storage_cost_1m_token_hour_usd: Option<EstimatedUsdPerMillionTokenHours>,
}
```

`context_window` is the required total model window. `max_input_tokens`
optionally narrows the exact route's legal input boundary; omission falls back
to `context_window`. `max_output_tokens` is the model's separate output
capability; omission leaves it unknown rather than inventing a value from the
window. The provider profile's `max_output_tokens` remains Tau's request-policy
cap: a nonzero request uses the smaller policy and model-capability value, while
zero continues to omit the request cap.
The harness initially dispatches the full provider-closed history. A typed
context-capacity rejection can authorize retreat to the previous useful closed
prefix.
Provider-specific whole-wire bytes are not compared with token-window metadata;
an adapter may enforce a separate whole-wire limit only when its transport
publishes a genuine byte-domain bound.
`input_modalities` declares what the exact provider/model route accepts as
prompt input, while `tool_result_modalities` declares what it accepts inside
native tool-result output. A tool that returns images is exposed only when both
lists contain `image`; omitted lists preserve legacy text-only behavior.

For a Chat Completions profile, declare these fields on only the exact
multimodal `models[]` entry:

```json
{
  "id": "Qwen/Qwen3.8-27B",
  "input_modalities": ["text", "image"],
  "tool_result_modalities": ["text", "image"]
}
```

The two image declarations are atomic and accept only canonical `[text,
image]` ordering. Tau rejects one-sided, image-only, repeated, or reordered
declarations before publishing models. Omission remains text-only. On an
opted-in route the Chat Completions adapter replays an image-bearing Function
result as a `tool` message with text followed by high-detail `image_url` data
URL parts, as accepted by llama.cpp. Do not set these fields merely because a
model name suggests vision support; the exact endpoint and loaded projector
must accept that wire shape.

<a id="chat-image-format-support"></a>

Tau usually prepares images as static WebP, even from PNG or JPEG sources.
The endpoint must decode both lossy VP8 and lossless VP8L, including alpha,
and accept PNG and JPEG images retained in history. The Chat Completions
adapter sends the canonical bytes without transcoding.

For standard WebP decoding in llama.cpp, use an `MTMD_VIDEO` build and put
both `ffmpeg` and `ffprobe` on the `llama-server` process's `PATH`. If the
endpoint lacks WebP decoding, remove both `input_modalities` and
`tool_result_modalities` to use the route in text-only mode until you
configure the decoder.

<a id="chat-image-limits"></a>
Set `image_limits` on an individual Chat model to control its image budget.
If you set it, supply three positive integers: `max_images` per request,
`max_aspect_ratio` (long side divided by short side), and `max_request_bytes`
for the complete serialized JSON, including history, tools, and text. See
[Renference](renference.md#native-tool-images). Enable vision separately.

With `image_limits`, Tau considers images newest first and keeps those that
fit. If you omit `image_limits`, Tau selects images in chronological order.
Both policies cap the per-request totals at 24 MiB for encoded image files and
32 MiB for data URLs. Tau preserves message order, roles, and tool call IDs,
and marks each omission in place. For local summaries, Tau selects images as
it would for ordinary inference on the same history prefix with the captured
controls, except that it leaves out the one-shot UI response schema. Tau sends
that schema only on eligible inference requests. Near the byte limit, the
schema can change which images Tau keeps even on a tool-free request. If
summary instructions or a continuation push the body over the byte limit,
Tau reports a local size failure before sending the request so the harness
can retry with a smaller prefix when possible. Tau also rejects oversized
text-only requests locally; a local size failure can trigger reactive compaction.

`supported_tool_types` also describes the exact route. An omitted or empty list
means no native tool support; providers must publish `function` or `custom`
explicitly. The harness owns tool definitions and execution and only exposes
definitions whose types appear in this list.

The built-in Chat Completions adapter is Function-only: its configured model
value must be `[]` or `["function"]`. A model without Function support must also
set `supports_parallel_tool_calls: false`.

`supports_parallel_tool_calls` is the effective route capability used to make
system-prompt guidance truthful; it is not merely abstract model metadata.
Omission defaults to false, and the harness forces it false when no tool type or
no effective tool definition is available.
Publishing a model means it is available; no separate `enabled` flag is needed initially.

The optional `est_*_cost_1m_usd` fields publish USD prices for ordinary input,
cached reads, cache writes, output, and cache storage per million token-hours.
Decimal strings preserve fixed-point values on the provider wire;
the built-in Chat Completions profile parser also accepts non-negative integer
JSON numbers. Fractional configured prices must use decimal strings with at most
six fractional digits so validation never rounds through binary floating point.
Missing fields resolve built-in default prices for known compatible model ids
(documented below for the built-in Chat Completions provider) and otherwise use
the central GPT-5.5-equivalent fallback: `$5`
uncached input, `$.50` cached input, and `$30` output per million tokens. This
fallback intentionally applies to local and free models too.

The harness applies the serving model's prices to each accepted usage record and
accumulates a self estimate per agent and an inclusive
creator-subtree estimate through authenticated same-session
`AgentStarted.creator` agent edges. Metadata `parent_agent` never creates cost
membership; completed descendants remain included until final session shutdown. If a
provider reports total input without cached-token detail, Tau treats all input
as ordinary input. Explicit cache observations clamp to total input in read,
write, then miss order. A missing cache-write price uses the ordinary-input
price; storage contributes only when both token-time usage and a storage price
are present. The status chip renders the independently compact-formatted pair
`$self/$subtree`; it is an **estimated equivalent API cost**, not a bill. It
accounts for reported cache writes and token-time storage but still ignores
long-context and other tiers, batch or service discounts, regional and negotiated
pricing, subscriptions, and private-route accounting. Ordinary response cost
estimates reset on restart. On Resume and sequence-continuing Initial/New, the
harness rebuilds costs from authorized, committed standalone accounting facts
and authenticated creator edges for the same session, including those of unloaded
durable members.
The display rounds aggressively to fit `$` plus three characters (`$.03`, `$2.1`,
`$23`, `$12k`).

### Runtime cache contracts

Provider models may publish an optional runtime-only cache contract. It
classifies the exact route as automatic-prefix, explicit-breakpoint,
explicit-object, or response-chain caching and separately declares sliding,
minimum, fixed, or unknown residency. Minimum residency is not a hard expiry,
and Tau never turns recent hits into a TTL or renewal guarantee.

The contract also declares read, expiry-patch, recreate, or unsupported renewal;
zero, one, unbounded-reasoning, or unknown output floor; request/read/write/output
quota treatment; an adapter-owned prefix-identity version; and privacy facts.
Privacy distinguishes volatile memory, extended provider retention, named
provider objects, proxy-specific state, and unknown storage. ZDR compatibility,
data-residency effect, and manual deletion availability remain explicit.
Unknown or provider-specific values must not be presented as compliant.
Automatic caches generally cannot be manually cleared.

The three existing raw model price fields remain the sole cache read, write, and
token-hour storage price authority. The broad equivalent-API fallback used for
display is not a provider fact and cannot drive cache policy. Contracts contain
no prompt, cache key, object name, timestamp, or residency history. They travel
only in transient model current state; Tau adds no refresh, PATCH, delete,
journaling, restart recovery, or cache lifecycle operation.

Generic Chat Completions and public Responses models may declare
`cache_contract` metadata. The adapter supplies prefix identity version `1`.
For example:

```yaml
cache_contract:
  kind: automatic_prefix
  ttl:
    kind: sliding_known
    seconds: 300
  renewal: read
  output_floor: zero
  quota:
    requests: counts_fully
    read_tokens: exempt
    write_tokens: counts_fully
    output_tokens: exempt
  privacy:
    storage: volatile_memory
    zero_data_retention: compatible
    data_residency: preserves_route_policy
    manual_deletion: unavailable
```

This is an operator assertion for one exact generic route. Tau does not infer it
from endpoint, provider/model name, OpenRouter routing, typed request controls,
cache usage, or recent responses. Current production backends have no typed
cache-object deletion, so generic profiles cannot declare manual deletion
support. The private ChatGPT/Codex route publishes response-chain recreation
with zero output but unknown TTL, cache billing, quota, and privacy. It omits
raw read/write/storage cache prices; the UI may still use its
non-authoritative central fallback estimate. Those unknowns deliberately
prevent safe scheduled renewal.

Anthropic's
[prompt-caching documentation](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)
defines explicit cache breakpoints with sliding five-minute and one-hour TTLs.
A cache hit refreshes the selected TTL, and a request with `max_tokens: 0` can
write or refresh a breakpoint without generating output.
The corresponding generic policy facts are `kind: explicit_breakpoint`,
`ttl: sliding_known` with `seconds: 300` or `3600`, `renewal: read`, and
`output_floor: zero`. Each declaration describes one exact route and one
selected TTL; it does not mean that Tau can select between TTLs or lower
Anthropic's nested `cache_control`.

Anthropic's
[published cache prices](https://platform.claude.com/docs/en/about-claude/pricing#prompt-caching)
are `1.25U` for a five-minute write, `2U` for a one-hour write, and `0.1U` for
a read, where `U` is the route's ordinary input price. For the same
cached-prefix token count, the discrete break-even read count is the least
integer `n` satisfying
`W + nR <= (n + 1)U`: one read for the five-minute mode and two reads for the
one-hour mode. This calculation uses only an exact route's explicit ordinary,
cache-read, and cache-write price fields; never use Tau's fallback estimate.
The result excludes uncached suffixes, output, mixed TTL breakpoints, Batch,
regional, residency, and negotiated price modifiers.

An operator may publish these facts for a generic route only when the configured
proxy itself guarantees one exact Anthropic cache mode. For example, a Claude
Sonnet 4.6 route with a proxy-enforced five-minute breakpoint can pair
`est_uncached_input_cost_1m_usd: "3"`,
`est_cached_input_cost_1m_usd: "0.30"`, and
`est_cache_write_input_cost_1m_usd: "3.75"` with the 300-second policy above;
a separately named proxy route that guarantees one-hour breakpoints uses
`"6"` as its write price and 3,600 seconds. These are declaration examples,
not built-in dispatch support. Tau has no native Anthropic backend and sends no
Anthropic pre-warm, refresh, or nested generic request controls. In particular,
Tau never turns the five-minute TTL into a roughly four-minute cadence and
never schedules traffic during unknown or unbounded idle.

Gemini's [explicit context caching](https://ai.google.dev/gemini-api/docs/caching)
stores a named provider object. Creation establishes an absolute expiry; the
provider can PATCH its `ttl` or expiry, and deletion is a separate provider
operation. A generic route that consumes an already-created object can describe
that provider contract without claiming Tau implements it:

```yaml
cache_contract:
  kind: explicit_object
  ttl:
    kind: fixed
    seconds: 3600
  renewal: patch_expiry
  output_floor: zero
  quota:
    requests: unknown
    read_tokens: unknown
    write_tokens: unknown
    output_tokens: unknown
  privacy:
    storage: named_provider_object
    zero_data_retention: incompatible
    data_residency: provider_specific
    manual_deletion: unavailable
```

`patch_expiry` records Gemini's documented object mechanism, not a Tau
operation. `manual_deletion: unavailable` likewise reports Tau's typed
capability: Gemini can delete the object, but no current Tau backend can create,
PATCH, or delete it. The object extends provider retention, is incompatible
with zero-data-retention operation, and has service/surface-specific residency.
The fixed TTL describes the configured object expiry, not a read-refreshed
deadline.

Generic Chat Completions profiles retain `extra_body` for non-conflicting
provider-specific request members, including an opaque reference to an object
an operator manages outside Tau. Tau preserves that escape hatch but does not
model a separate cache-object identity, lifecycle, or accounting state in
runtime metadata or journals. It preserves the opaque configured request member
in the profile and clones it into each attempt. Operators must account for the
object's lifetime and lifecycle externally. The normal raw cache-price fields
can state the exact route's token-hour storage rate; for example, Gemini 2.5
Flash's listed rate is `$1` per million token-hours. Tau adds a storage estimate
only when a backend reports `storage_token_micros`; generic Gemini-compatible
routes do not parse or infer that usage from an object reference.

Gemini implicit caching is a separate automatic-prefix optimization. A generic
route may declare it only as `kind: automatic_prefix`, unknown residency,
unsupported renewal, and unknown output floor unless its exact compatibility
surface documents more. Tau's support is limited to keeping compatible request
prefixes stable through its normal deterministic request lowering. It sends no
keepalive, prewarm, cache-object, or lifecycle traffic, and a hit never proves
a TTL or permits a renewal schedule.

OpenAI's
[prompt-caching documentation](https://developers.openai.com/api/docs/guides/prompt-caching)
defines different contracts for GPT-5.6-and-later and older models. An exact
GPT-5.6 generic route that opts into Tau's typed OpenAI cache controls may
declare `kind: explicit_breakpoint`, `ttl: { kind: sliding_known, seconds: 1800 }`,
`renewal: read`, and `output_floor: unknown`. Cache creation and each successful
cache reuse start a fresh 30-minute window. This is a provider-owned sliding
lifetime, not Tau keepalive traffic: Tau sends no standalone cache refresh
unless the separately disabled-by-default refresh scheduler is explicitly
configured and admits one under its own policy. Ordinary read/write observations
still do not establish this contract for another route.

The same exact GPT-5.6 route may publish OpenAI's explicit ordinary-input,
cached-read, and cache-write prices. For example, the short-context
`gpt-5.6-sol` comparison rates are `$5`, `$0.50`, and `$6.25` per million
tokens. The basic model fields do not represent OpenAI's long-context tier, so
cost comparisons using them must exclude that tier; the central fallback is
not a provider fact. Select `compat.cache_usage: open_ai` on Chat Completions
only when the endpoint uses OpenAI's documented usage shape. Public Responses
already parses `cached_tokens` and
`cache_write_tokens`. Those counters measure an ordinary request; they do not
prove expiry or renewal.

Models before GPT-5.6 require a separate declaration. Their documented typical
in-memory eviction after 5–10 minutes and possible retention for up to one hour
are not a guaranteed TTL, so a conservative automatic-prefix declaration uses
`ttl: { kind: unknown }`, `renewal: unsupported`, and `output_floor: unknown`.
The retired `prompt_cache_retention` request control selected a legacy OpenAI
retention policy; it never turned typical behavior or a maximum into a minimum,
fixed, or sliding policy fact. Its former `24h` value is not equivalent to the
new public cache `ttl: 30m` contract.

Tau's cache-refresh scheduler is disabled by default. Opt in globally:

```yaml
provider_cache_refresh:
  enabled: true
  max_idle_seconds: 300
```

`max_idle_seconds` accepts `1..=86400`; the default is 300. The scheduler uses
only exact routes with sliding read renewal, zero output, volatile ZDR-compatible
storage that preserves route residency, concrete quota classes, and explicit
ordinary/read/write prices. It requires both a reported write and the
price-derived number of later reads before one refresh is economical. It resends
the exact full successful prompt prefix—including prior user/tool context and
tool schemas—through the existing non-generating prewarm operation. This
sensitive resend is why opt-in is explicit.

A refresh can run only before its own deadline and while the harness still
waits for a foreground tool call from that response. Cancellation ends the
wait immediately, even before the harness records the terminal event.
Refreshes yield to real prompts and use at most two slots globally and one
per Provider. Approval waits do not admit work because they have no typed
deadline. A real prompt, cooldown, exact idle/residency deadline, route or
prefix change, shutdown, or
rotation suppresses or cancels work. The Provider reports a correlated terminal;
cancel delivery alone does not release scheduler capacity. Each qualifying read
creates a new observation generation, and each generation authorizes at most one
attempt. Effective horizons from one through nine seconds become due one second
before their exclusive stop (immediately for one second); longer horizons retain
bounded random jitter. Failure never creates a prompt retry. Keys, evidence,
jitter, and lifecycle state are process-only and never journaled or restored.

Hardcoded ChatGPT/Codex comparison prices come from OpenAI's provider-owned
[API pricing table](https://developers.openai.com/api/docs/pricing). GPT-6
models publish their standard short-context ordinary-input, cached-read,
cache-write, and output rates. These are API-equivalent estimates, not private
subscription billing; they exclude long-context and service-tier variants.
Other private ChatGPT models continue to omit cache rates. Configured compatible
providers own their explicit values; refresh those profile fields from that
provider's basic public pricing table. The built-in Chat Completions
provider ships default prices for known compatible model ids without explicit
profile fields: the retired `deepseek-v4-flash` alias now routes to V4.1 Flash.
Tau uses a **conservative peak estimate** from DeepSeek's
[pricing table](https://api-docs.deepseek.com/quick_start/pricing)
(`$0.30` uncached input, `$0.006` cached input, `$1.20` output per million
tokens), not exact time-of-day billing. Off-peak rates are half those values;
Tau does not select them based on local wall-clock time. Explicit profile
overrides still win per category.

The [September 29, 2026 shipped-price audit](provider-price-audit.md) records
all hard-coded rates and their limits. Unknown models, including unpriced
OpenRouter routes, still use the non-authoritative fallback. Dynamic discovery
and user overrides are not a verified fixed tariff catalog.

The harness records which extension sent the snapshot and uses that as routing state.
If multiple snapshots advertise the same provider-qualified `ModelId`, the
harness rebuilds the registry in lexicographically sorted extension-source
order; the last advertisement wins both metadata and routing. A bounded ordinary
warning reports the collision without changing that deterministic behavior.
It also re-emits current provider snapshots to provider-event subscribers and translates the metadata into harness model/role/selection state for the UI: context window, effort choices, verbosity choices, thinking-summary choices, and role descriptions.

Prompt execution for provider-published models is directed to the extension that owns the selected `ModelId`; it is not broadcast to every provider or agent.
This mirrors Tau's tool routing model.

## Execution events

Provider execution should use provider-named events, not `agent.*` events:

- `provider.prompt_submitted_reported`
- `provider.response_updated_reported`
- `provider.response_finished_reported`

These should keep the semantics of the current agent execution events as much as possible:

- submitted = the provider accepted the prompt and started work
- updated = transient append deltas for newly generated displayable assistant
  text and reasoning text, plus small compaction/status metadata when relevant
- finished = final response, tool calls, usage, stop reason, backend metadata

Providers must not repeat the full accumulated assistant/reasoning text in
intermediate updates. `provider.response_finished.output_items` remains the
complete durable response and is where ordered final provider items, including
tool calls and opaque provider items, are committed. Provider-authored retry or
diagnostic text must be sent as update `status`, not as assistant message
deltas.

Providers must not write one `provider.response_updated_reported` event for every
upstream stream chunk. They may emit the first non-empty streamed response/progress
sample promptly so UIs learn that output has started. Later non-terminal reports
are batched and emitted at most once per second per prompt; later byte changes are
accumulated, not a reason to emit early. A terminal flush is allowed immediately
before `provider.response_finished_reported`; only a correlated report accepted
by the harness terminal pipeline closes the prompt.

Providers attach public content-free `response_stats` previous/current samples to these rate-limited updates. Providers own prompt-local response byte counting because they read the upstream stream, and first-party providers advance that counter from lower-layer received backend response bytes before semantic parsing so progress does not wait for a complete response item. `previous` is the last provider response sample that was actually emitted for that prompt, while `current` is the new cumulative sample measured since backend request dispatch.

Providers may set `first_semantic_output_elapsed_micros` to the finite-attempt
duration from first backend send/enqueue until their first synchronously accepted
semantic output. Follow the exact qualifying and excluded categories in
[SPEC-provider-response-streaming](../specs/SPEC-provider-response-streaming.md);
in particular, function arguments and custom-tool input must be non-empty, and
opaque reasoning qualifies only when a material completed item is accepted.
Capture the value before update batching and repeat it unchanged on later
samples. Omit it when unsupported or not observed. For ordinary inference,
include the measurement as `dispatch_to_first_semantic_us` in the terminal
report, even if batching suppressed the live update. Tau retains the terminal
measurement for offline accounting.

The harness first commits the report, then validates provider prompt ownership, fixes
routing identity, and publishes canonical `provider.response_updated`. It must not
strip `response_stats`, derive its own response byte counters, or publish a separate
response-throughput projection. UI clients render live response throughput directly
from canonical provider updates. Stats-only updates are valid when no displayable text,
status, or compaction changed. The complete authority and terminal contract is
[SPEC-provider-execution-reports-and-canonical-facts](../specs/SPEC-provider-execution-reports-and-canonical-facts.md).

First-party providers abort high-confidence tight stream loops with
`stop_reason: repetition_detected`: assistant/reasoning/tool-argument deltas are
checked per output item with bounded exact-match suffix detectors. On abort the
provider sends a `provider.response_updated_reported` status with
`clear_response: true`, then a `provider.response_finished_reported` response with
empty `output_items` and a bounded display `error`.

Provider final responses may contain tool calls, but providers do not execute Tau tools.
The harness routes tools and sends follow-up prompts back to the selected provider when needed.
Providers that receive function-call arguments from upstream as JSON text must
store both forms in finished output items: parsed CBOR in
`ToolCallItem.arguments` for validation/tool dispatch, and the original JSON
string in `ToolCallItem.raw_arguments_json` for provider replay/cache identity.
Replay should prefer the raw sidecar when present and serialize parsed CBOR only
for old persisted records or calls that never had provider-wire JSON.

Chat Completions transcript replay is semantic rather than a byte-for-byte
provider-message round trip. It preserves the `messages[]` content Tau needs to
continue the conversation — roles, visible text, reasoning text when exposed,
tool calls, tool results, and raw function-call argument strings — but it does
not preserve arbitrary provider-specific assistant-message fields. Add opaque
Chat Completions sidecars only for concrete provider-required replay/cache or
correctness needs.

Responses providers should likewise preserve raw assistant `message` output
items in `MessageItem.responses_raw_json` when available. The typed role, text,
and phase define the message's meaning. The raw sidecar preserves provider-owned
IDs, statuses, annotations, content-part boundaries, and unknown fields for
replay and cache fidelity. On compatible replay, Tau keeps unrecognized Codex
phase strings as provider syntax and leaves absent phases absent. It omits
output-only token counts and provider-supplied host attestations from Codex item
metadata in requests.

Transcript replay proves persisted reconstruction, not backend transport
execution. ChatGPT/Codex request lowering, WebSocket frame parsing, pooling,
reconnect, cancellation, deadlines, and fallback policy are covered separately
by focused provider-local transport tests.

## Roles

Roles are harness-owned.
A role points at a model and may include model parameters.

```rust
Role {
    name: "smart".into(),
    model: ModelId::new("chatgpt", "gpt-5.3-codex"),
}
```

The harness owns role resolution and first-model selection.
The UI displays and edits resolved harness state; it should not do provider resolution itself.

## State

Provider-specific config and runtime state should live with the provider extension / provider storage.
There should be no global model-registry config file that describes every provider runtime.

A provider owns its own:

- auth state
- cached tokens
- endpoint/runtime settings, if any are needed later
- transport caches or pools
- internal metadata

For the built-in ChatGPT/Codex Responses provider, auth presence is enough to enable the provider namespace:

- `chatgpt/*` is available when ChatGPT OAuth state exists

No separate enable flag is needed for registered profiles.

## Built-in first-party provider

The built-in provider extension currently covers four profile kinds:

- `chatgpt` for the ChatGPT / Codex Responses backend
- `chat_completions` for user-named OpenAI-compatible profiles with explicit
  model lists
- `openrouter` for user-named profiles with explicit or fetched model lists
- `responses` for user-named public Responses profiles with explicit model lists

These are deliberately three backend contracts, not one generic OpenAI client.
`tau-provider-chat-completions` implements the OpenAI-compatible
`POST /chat/completions` HTTP/SSE surface used by local servers such as llama.cpp,
remote compatible endpoints, and OpenRouter. It supports optional bearer auth,
Function tools, streamed tool-call arguments, semantic transcript replay,
reasoning/usage compatibility controls, and non-conflicting `extra_body` fields.
The extension owns its serialized profiles, model publication, OpenRouter
discovery, public stream sampling, and finite-attempt reports. The backend
performs one finite typed attempt; the harness owns logical retry scheduling.

For Renference's capabilities and why Tau uses the shared provider path, see
[Renference in Tau](renference.md).

### Inheriting a provider profile

A config-owned built-in provider profile can name one parent in the top-level
`inherits` field. Use the profile name without `.json`. The parent must be in
the same extension instance's config directory, not the state directory. You can
chain up to 32 parent links. Missing parents and cycles are errors. Tau validates
and registers both profiles independently.

The child inherits omitted top-level settings, including `kind` and `models`.
A child field replaces the whole parent field: arrays and objects do not merge.
For example, an explicit `models` array replaces the entire inherited model list.
Every profile must declare its own `credential`, even if it uses the same
endpoint. Tau never inherits a credential or a named Secret binding.
`tau provider list` uses resolved settings; `tau provider show` displays the
original file. The CLI won't overwrite, remove, or rename a config profile
while another profile inherits from it. Edit a shared parent in your config
source instead.

### Local Chat Completions over a Unix socket

If `ren.json` already defines the models and compatibility settings, add a
config-owned `ren-local.json` that changes only how Tau connects:

```json
{
  "inherits": "ren",
  "base_url": "http://localhost/v1",
  "unix_socket": "/run/llama.cpp/server.sock",
  "credential": {"kind": "none"}
}
```

Restart Tau and select `:model ren-local/<model-id>`. `ren` keeps its original
connection and credential. The socket profile is explicitly unauthenticated.

If you do not already have a profile to inherit, define a standalone profile
such as `llama-cpp-uds.json`:

```json
{
  "kind": "chat_completions",
  "base_url": "http://localhost/v1",
  "unix_socket": "/run/llama.cpp/server.sock",
  "credential": {"kind": "none"},
  "models": [{"id": "local-model", "context_window": 8192}]
}
```

Use the server's actual model ID and context window. Restart Tau and select
`:model llama-cpp-uds/local-model`;
adding the file does not change the default. Set `unix_socket` in the profile
JSON; `tau provider add chat-completions` continues to set up TCP profiles.

The optional top-level `unix_socket` must be an absolute filesystem path
accessible to the provider extension process. `base_url` must use plain `http`
without userinfo, a query, or a fragment. Its authority supplies the HTTP `Host`
header, and Tau appends `/chat/completions` to its path. Tau does not resolve
or connect to that authority. Both inference and local summaries use only the
socket, with no TCP fallback, proxy, or redirects. Tau does not probe the socket
at startup: if it is missing or inaccessible, requests on that profile fail.
Profiles without `unix_socket` keep their existing network behavior.

### Chat Completions compatibility

On a direct Chat Completions route with Renference grammar support, set
[`compat.scheme_exec_grammar`](renference.md#experimental-scheme-grammar) to
`true` to constrain Scheme `exec.code`. Tau reserves
`tool_argument_grammars` in `extra_body` at every level.

Set `compat.json_schema` to `true` on a direct Chat Completions route to use
OpenAI-style `response_format` with
[`tau exec --require-response-schema`](cli-exec.md#require-a-json-answer).
The setting defaults to `false`. Enable it only on servers that accept this
wire format, such as [Renference](renference.md#structured-answers). Remove
conflicting `extra_body.response_format` from provider, model and effort
overrides.

Tau sends the hint on the first ordinary inference of a submitted task or
correction if there are no active tools, hosted tools, or status or attention
trailers. Native decoding requires the journal to activate the exact original
committed prompt occurrence. If pre-inference compaction replaces that
occurrence, Tau omits the hint and still validates the answer locally. Tau also
omits the hint for tool continuations, summaries, forwarded profiles, and
unsupported schemas. `tau exec` validates only the settled
answer, not intermediate outputs. If the provider rejects the
request, Tau handles it as an ordinary provider error without automatically
retrying with the hint removed.

Use object-valued schemas. At each node, use either `const` or `enum` as the
sole assertion, or specify one explicit `type` as a string. An `enum` can list
up to 16 alternatives. You can add `title` and `description` to any of these
nodes. Nodes with `type` can also use `properties`, `required`,
`additionalProperties`, and `items`. Count the root toward the limit of 16
schema levels. Tau uses only local validation for schemas outside this subset,
including those with references or combinators. Check semantic correctness
separately.

`compat` may appear at provider or model level. When a model has `compat`, that
object fully replaces the provider object; fields do not merge. A configured
`reasoning_effort.mapping` requires a non-empty sequence of strictly increasing
portable cut points and native effort values. The first cut point must be `0.0`.
Cut points at or below `0.5` belong to the higher band that starts there; cut
points above `0.5` belong to the preceding lower band. Thus a standard medium
range is `[0.35, 0.65]`, while providers remain free to configure asymmetric
cuts. Its wire policy is:

- `open_ai`: publish and send the distinct `none` through `high` spellings;
- `literal`: preserve extended `xhigh`/`max` instead of folding them to `high`
  while retaining the shared provider spellings;
- `omit`: publish one fixed configured effort but send no top-level field.

Omitting `reasoning_effort` normally publishes unsupported control and sends no field. Use
`omit` only for one fixed server-side effort, such as
`mapping: [{"from": "0.0", "level": "xhigh"}]`; publishing several values would
imply a choice the wire cannot convey.

Tau matches configured model IDs that equal `qwen4:35b-a3b` or append a hyphen
and a nonempty suffix with no `/`, as in `qwen4:35b-a3b-mtp`. For those IDs,
Tau uses a Qwen4 effort mapping when the inherited provider mapping is absent
or uses a standard OpenAI mapping. For Glimmer, this rule matches only the
exact Renference ID `muse-glimmer-1.5`.
Tau sends literal `low` below `0.35`, `high` from `0.35` through `0.8` inclusive,
and `xhigh` above `0.8`. Portable effort `0.5` sends `high`: the Qwen4 llama.cpp
template rejects `medium`, and Renference maps Glimmer's `medium` to `high`.
See the [Glimmer profile example](renference.md#muse-glimmer-15).

Tau preserves other inherited compatibility settings. A custom provider effort
mapping or an explicit model `compat` object takes precedence over either
model default. If you set model `compat` without `reasoning_effort`, Tau sends no
effort selector.

Provider profiles using the former `efforts: ["low", ...]` shorthand must migrate
to explicit bands. For example:

```json
"reasoning_effort": {
  "mapping": [
    {"from": "0.0", "level": "low"},
    {"from": "0.35", "level": "medium"},
    {"from": "0.65", "level": "high"}
  ],
  "wire": "literal"
}
```

Put this object in provider-level `compat` to define the provider default, or in
one model's `compat` to replace that complete provider compatibility object for
the exact model.
`reasoning_replay` selects `reasoning_content`, `reasoning`, or `both` for
assistant history. The default is `reasoning_content`.
`single_initial_system_message: true` retains Tau's leading system prompt but
rejects any later System or Developer transcript message before dispatch.
`tool_choice: false` omits that optional selector. Auto still sends configured
Function definitions and relies on the endpoint default; None omits the
definitions too, so disabling tool calls remains effective. It defaults to
`true` for ordinary configured Chat Completions routes. Models default
`supported_tool_types` to `["function"]`; set it to `[]` only for a route that
has no native Function interface, and set `supports_parallel_tool_calls: false`
with it.

### Qwen3.8 text-only local profile

Use a dedicated Chat Completions profile for `Qwen/Qwen3.8-27B`. Set
`context_window` to the server's actual `--max-model-len`, not the model's
262,144-token architectural maximum unless the server really reserves it. This
text-first profile intentionally does not advertise image input:

```json
{
  "kind": "chat_completions",
  "base_url": "http://127.0.0.1:8000/v1",
  "credential": {"kind": "none"},
  "extra_body": {
    "chat_template_kwargs": {
      "enable_thinking": true,
      "preserve_thinking": true
    },
    "temperature": 1.0,
    "top_p": 0.95,
    "top_k": 20,
    "min_p": 0.0,
    "presence_penalty": 0.0,
    "repetition_penalty": 1.0
  },
  "models": [{
    "id": "Qwen/Qwen3.8-27B",
    "context_window": 65536,
    "compat": {
      "stream_options": true,
      "reasoning_effort": {
        "mapping": [
          {"from": "0.0", "level": "low"},
          {"from": "0.35", "level": "medium"},
          {"from": "0.8", "level": "xhigh"}
        ],
        "wire": "literal"
      },
      "reasoning_replay": "both",
      "single_initial_system_message": true
    }
  }]
}
```

For local servers with long queue or prefill waits, set
`"application_idle_timeout_secs": 600` at the top level of the
`chat_completions` profile JSON to allow ten minutes without semantic output.
The default is 300 seconds; accepted values are positive integers up to
4294967295. The clock starts at backend dispatch and includes the wait for
response headers. Only accepted nonempty assistant text, reasoning, tool names,
or tool
arguments renew it; SSE comments, usage, and other metadata do not. This applies
to ordinary inference and local-summary requests. The thirty-minute absolute
request cap, cancellation polling, and transport connection limits stay
unchanged. Longer idle limits delay recovery from a stalled server. This is not
a `harness.yaml` key or a model-level override.

Select a numeric role intensity whose published mapping resolves to `xhigh` for
Qwen's recommended/default thinking mode. The adapter sends literal `low`,
`medium`, or `xhigh` only when the profile publishes them. Some local servers,
including current llama.cpp releases, do not accept the top-level
`reasoning_effort` extension. For those servers, configure
`"reasoning_effort": {"mapping": [{"from": "0.0", "level": "xhigh"}],
"wire": "omit"}` so Tau publishes fixed `xhigh` behavior while relying on Qwen's
default template behavior.
Keep `preserve_thinking: true` and `reasoning_replay: "both"` for tool
continuations.

For non-thinking, use a separate profile with no `reasoning_effort` block and
set `chat_template_kwargs.enable_thinking` to `false`. Use Qwen's fixed
non-thinking sampling values (`temperature: 0.7`, `top_p: 0.8`, `top_k: 20`,
`min_p: 0.0`, `presence_penalty: 1.5`, `repetition_penalty: 1.0`) rather than
changing them dynamically between turns.

Start conservatively with
`TAU_BUILTIN_PROVIDER_PROMPT_CONCURRENCY=1`. Increase concurrency only after the
server's batching, KV-cache allocation, and memory headroom are measured under
the configured context limit. Tau supports Qwen's streamed reasoning, visible
text, single and parallel function calls, raw JSON argument replay, terminal
usage-only chunks, and continuation. Qwen's template does not support later
system or Developer messages, so this profile rejects those shapes before
dispatch while retaining the one initial system prompt.

Chat Completions profiles parse provider-specific cache counters only when
`compat.cache_usage` explicitly selects `open_ai` or `deep_seek`; omission
ignores cache-only fields while retaining ordinary input/output usage. Public
Responses and private ChatGPT routes use their native OpenAI response shape.
Anthropic/Gemini compatibility routes remain best-effort and expose no native
cache parsing or object lifecycle.

Private ChatGPT cached-input counts remain provider-reported usage. Tau no
longer synthesizes an exact cache-read ceiling for Sol, Terra, or Luna because
the backend's observed cache boundaries no longer match the former fixed
geometry. When no exact ceiling is available, the CLI marks cache efficiency
with `?`. On consecutive supported private Responses WebSocket turns, the CLI
can passively learn one of the observed 128-token or shifted 1,024-token
reported-read regimes after two consecutive matching predecessor/read
observations, then apply that provisional geometry to the following turn. It
requires unchanged typed model controls and route/model continuity, stays
within the prefix sizes covered by the observations, and falls back to the
generic estimate when evidence is missing, ambiguous, stale, or changes regime.
The current read never becomes its own calibrated denominator, and the estimate
does not alter provider counters or publish an exact ceiling.

DeepSeek Chat Completions routes must explicitly select both
`compat.stream_options: true` and `compat.cache_usage: deep_seek`. The first
uses the existing `stream_options.include_usage` request member; the second is
the sole authority for parsing `prompt_cache_hit_tokens` and
`prompt_cache_miss_tokens`. Those counters are response-local telemetry with
probabilistic residency, not a cache-policy declaration or TTL evidence.

OpenRouter profiles and discovered models select streamed OpenAI-compatible
cache read/write telemetry by default. Tau publishes no OpenRouter cache policy,
does not send cache controls, and drops configured generic cache contracts on
that route: OpenRouter can choose a different upstream provider, so a response
cannot establish cache mechanism, privacy, residency, renewal, or lifecycle.
Its observations consequently retain unknown expiry confidence. Neither
DeepSeek nor OpenRouter observations schedule a keepalive. Any future
latency-oriented keepalive needs a separate explicit operator budget with
privacy and quota visibility; it cannot infer a cadence from eviction or a
recent cache hit.

OpenRouter discovery also treats `supported_parameters` as exact, independent
route metadata. `tools` publishes Function support, `tool_choice` controls
whether Tau sends that selector, and `parallel_tool_calls` enables parallel
requests only when `tools` is also present. With tools but no `tool_choice`, Auto
sends definitions and relies on OpenRouter's documented default; None omits both
definitions and selector. Missing, null, and empty metadata grant no capability.
Tau leaves OpenRouter's `provider.require_parameters` at its default so unrelated
optional request fields do not unnecessarily remove endpoints.

Generic OpenAI-compatible routes may opt into typed cache request controls only
when the exact configured route supports them. Tau never infers these controls
from a provider name, model name, base URL, or OpenRouter route. `extra_body`
cannot supply `prompt_cache_key`, retired `prompt_cache_retention`, or
`prompt_cache_options`; typed compatibility owns those top-level fields.

For ordinary Chat Completions inference, Tau merges top-level `extra_body` keys
in provider, model, then reasoning-tier order. Each layer replaces nested values
in full and follows the same reserved-field rules. This example uses the same
sampling settings across tiers and gives higher tiers larger output budgets:

```json
{
  "id": "qwen4:35b-a3b",
  "extra_body": {
    "temperature": 0.6,
    "top_p": 0.95,
    "top_k": 20,
    "presence_penalty": 1.2
  },
  "effort_overrides": {
    "low": {"max_output_tokens": 8192},
    "high": {"max_output_tokens": 16384},
    "xhigh": {"max_output_tokens": 32768}
  }
}
```

An `effort_overrides` entry can also contain `extra_body`. After resolving
portable effort and aliases, Tau uses the native selector it sends to look up
the override. If Tau sends no selector, as with omitted or fixed effort, it
applies only the provider and model defaults. The optional tier cap must be a
positive integer and can only lower the limit set by the provider cap and model
output capability. Set the provider cap to at least `32768` to use all three
budgets in the example. A provider cap of `0` still omits the wire limit. Set
`compat.max_completion_tokens: true` on the effective route to send
`max_completion_tokens` instead of `max_tokens`. Local summary compaction keeps
its existing provider settings and summary-specific limits.

If the model hits the output limit after emitting only replayable reasoning, Tau
can continue once from the reasoning it retained. The diagnostic shows the
reported output-token count, or the number of retained reasoning bytes if no
count is available. Tau does not trigger this continuation for partial answers
or truncated tool calls.

Chat Completions provider or model compatibility selects cache mode and lifetime
independently:

```yaml
compat:
  openai_prompt_cache:
    key: agent
    options:
      mode: implicit
      ttl: 30m
```

```yaml
compat:
  openai_prompt_cache:
    key: agent
    options:
      mode: explicit
      ttl: 30m
      boundary: system_prompt
```

`key: agent` derives Tau's stable `tau:<agent-id>` key; profiles cannot select
an arbitrary shared key. Implicit mode sends
`prompt_cache_options: { mode: implicit, ttl: 30m }` and no content marker, so
the provider selects any breakpoint. It deliberately accepts that the provider
can choose a volatile suffix and, where the route prices cache writes
separately, can charge a write premium. Explicit mode instead marks the end of
the non-empty system prompt and sends `mode: explicit`, so Tau does not create
an implicit suffix breakpoint. `boundary` is forbidden in implicit mode and
required in explicit mode. The former `retention: in_memory` / `"24h"` profile
control is rejected with migration guidance: legacy
`prompt_cache_retention: "24h"` and the new `ttl: 30m` are different provider
contracts and Tau deliberately does not translate one into the other. The
retired `compat.prompt_cache_key: bool` is invalid.

Public Responses profiles accept the same independent controls at provider or
model `compat`:

```yaml
compat:
  openai_prompt_cache:
    key: agent
    options:
      mode: explicit
      ttl: 30m
      boundary: first_input_text
```

Public Responses also accepts implicit
`options: { mode: implicit, ttl: 30m }` without a boundary or marker. Explicit
mode marks the earliest Tau-constructed non-assistant `input_text` block for
per-agent, multi-turn cost control, not cross-agent reuse. For `gpt-6.2-astra`
and `gpt-6.2-sol` at `https://api.openai.com/v1`, Tau sends the reusable first
section of its built-in prompt as the first developer message, making that
section eligible for prefix reuse without guaranteeing a cache hit. The
prefix includes the stock envelope interpretation rule regardless of history
or recall. The remaining template text stays in top-level `instructions`.
Custom templates without a known boundary stay
entirely in `instructions`.
`chatgpt-plan` uses the same placement before tool declarations and history,
without sending explicit cache options. Other models and compatible endpoints
keep the harness prompt in top-level `instructions`. In explicit mode, if no
eligible block exists, Tau rejects the request locally rather than sending
explicit options without a marker. HTTP/SSE and WebSocket serialize the same
cache fields; neither public route emits legacy `prompt_cache_retention`.

### Scoped provider credentials

`tau provider add` defaults to mutable state under the selected enabled built-in
provider extension instance. `--config` writes the credential-free JSON to XDG
config instead, and `--config --output -` prints canonical JSON for redirecting
into dotfiles while publishing any required host-local Secret record:

```text
$XDG_CONFIG_HOME/tau/providers/<extension>/<provider>.json
$XDG_STATE_HOME/tau/provider-state/<extension>/<provider>.json
$XDG_STATE_HOME/tau/secrets/ext/<extension>/providers/<credential-id>/{oauth,api-key}.json  # authenticated only
```

If an instance still has files in `$XDG_STATE_HOME/tau/providers/<extension>/`,
Tau warns and keeps reading and writing there unless that directory is config.
Stop Tau and move the profiles to `provider-state/<extension>/` under the state
root. Leave credentials in place. Tau rejects two populated state directories.

Config and state names form a disjoint union. A duplicate fails startup even when
both files are identical; neither source overrides the other. Config symlinks and
read-only Nix store files are supported. `tau provider list` reports `config` or
`state`, `show` prints the credential-free JSON and source path, and `remove`
infers a unique source or accepts `--config`/`--state`. ChatGPT rows whose OAuth
credential is absent or expired include the exact `tau provider login` command
needed to repair that profile.

Harness `aliases.providers` entries resolve the provider component of
configured role models and interactive model references. For example,
`subscription: codex-work` routes `subscription/gpt-5.5` as
`codex-work/gpt-5.5`; it does not rename, copy, load, or redirect provider profile files, credentials, extension instances, or
`tau provider` command arguments. The canonical target profile must still exist,
authenticate, and publish the selected model.

Provider aliases also accept nonempty candidate lists:

```yaml
aliases:
  providers:
    codex: [chatgpt, chatgpt-fedi]
```

Tau retains the requested alias and chooses a concrete provider for each loaded
agent context. Ordinary turns and quota updates keep that choice, preserving
cache continuity. New agents and successful compactions choose again. Failed or
rejected compactions keep the old choice. Reconnecting to the live harness keeps
it; a cold resume may choose again, as before. Neither alias intent nor the
context choice adds a durable per-agent preference; existing recovery checkpoints
still own their captured concrete model.
Concrete runtime model overrides remain unchanged. Model aliases stay scalar
and resolve only in startup configuration.
Later config layers replace a provider alias's entire scalar or list value;
`TAU_PROVIDER_ALIASES` accepts JSON arrays too. Dedicated `--provider-alias`
flags continue to set scalar targets.

Selection uses accepted live account quota, or cached startup usage hints when
no live observation exists, without a network request or refresh wait. Among
known candidates, Tau chooses the greatest remaining percentage, using the
most-used account window as the bottleneck. A known zero beats an unknown value. Tau chooses randomly for ties and all-unknown
lists. Nested aliases choose their targets first within each context's selection;
duplicate resolved targets within a list do not add weight. Every branch is
validated, including unused branches, and empty lists and nonidentity cycles
fail startup.

Compaction itself uses the old context's provider. Its replacement retains that
provider's identity, while the next context selects a destination. Compatible
private ChatGPT account routes may attempt unchanged opaque replay; incompatible
opaque replacements fail before dispatch rather than losing history or
automatically migrating it. See
[best-effort provider switching](../specs/REQ-best-effort-provider-switching.md).

Hints remain usable past the UI's freshness cutoff but expire at the earliest
reported reset or one observed window duration after the usage observation.
Any expired or invalid constraint makes that account unknown; Tau never assumes
usage resets to zero. Relative timing and calibrated absolute timing bound
expiry; an absolute reset without calibration is treated as a best-effort local
timestamp.

Accepted, merged, nonempty quota observations feed private per-provider files
under the instance state directory's `provider-usage/` directory. These hints
contain only configured names, percentages, and local validity times—not
credentials, account IDs, route bindings, or provider epochs. A bounded lossy
worker replaces files atomically; missing, corrupt, unreadable, or unwritable
files do not fail startup or live work. Empty bootstrap observations and ordinary
teardown retain previous hints. Memory-only harnesses do not write them.
These files do not populate live quota, the UI, or semantic journals.

This is account-level balancing, not model-specific applicability, exploration,
reservation, failover, or strict round-robin. Concurrent launches may choose the
same account, and changing credentials behind a configured name can leave stale
hints until the next observation or expiry.

`tau provider login <profile>` hydrates or refreshes an existing profile without
changing its config- or state-owned settings. It publishes only the host-local
typed Secret record, revalidates the exact profile source and bytes before the
write, never replaces a config symlink, and never creates a shadow state profile.
Use `tau provider --extension <instance> login <profile>` for a renamed built-in
provider instance. Bare `tau provider add chatgpt` offers this login path when the
default config-owned `chatgpt` profile needs authentication; noninteractive use
prints the exact command instead of starting OAuth.

`tau provider rename <old> <new>` renames only the unique config- or
state-owned profile filename. It does not parse or rewrite profile bytes, move
credentials, or modify `harness.yaml`; the profile's stable opaque credential
identity keeps the existing host-local credential usable after the rename.
The command rejects a missing, duplicated, or colliding profile name before
renaming anything.

Before upgrading, stop older Tau processes that share the same state directory.
The built-in provider converts credentials from JSON to CBOR in place as it
loads them, so you keep your logins and settings. Leave the Secret files where
they are and keep their `.json` suffix. Older versions cannot read converted
records.

Settings contain backend and model metadata plus either a stable opaque
credential identity and a closed credential-slot kind or, for supported local-compatible profiles, the exact
explicit marker `"credential": {"kind": "none"}`. They never contain OAuth
tokens or API keys. The keyless marker performs no Secret lookup and makes the
profile fully portable. Omitting `credential`, adding fields to the keyless
object, or using keyless mode for a provider kind that requires authentication
remains invalid; losing a referenced Secret therefore never turns an
authenticated profile into unauthenticated network requests. The runtime loads
referenced version-zero credentials before model publication and at prompt
boundaries. Initial and retry preparation carries no prompt content and runs
asynchronously with a 30-second Secret-response deadline. Prepared attempts
retain accepted order even if reads or OAuth refreshes finish out of order.
A Ready grant reserves one worker slot before the harness materializes and sends
the prompt. Cancellation removes only the affected reservation, and late
results have no runtime authority. Credential rotation
therefore takes effect without restart;
settings changes require a full harness restart. Provider-process restart does
not reload either directory, and Tau creates no imported copy or watcher.
Missing or malformed referenced credentials exclude that provider. If prompt-time
hydration positively finds a ChatGPT OAuth Secret absent, the initiating retry
status names the provider and prints `tau provider login <profile>`; it does not
print the Secret path or storage error. Other hydration failures keep the generic
authentication/configuration retry status.
Initial Configure validates the complete bounded settings snapshot before
retaining it or publishing any model. One invalid filename or profile—including
legacy `api_key_secret`, inline API keys, or mixed credential fields—rejects the
whole snapshot, publishes no models or Ready, and produces one mandatory,
replayable, redacted configuration warning. Re-register the invalid profile;
startup does not rewrite or migrate persisted settings.

The old `$XDG_STATE_HOME/tau/provider-settings/` location is not inspected at all.
Move only its credential-free JSON manually into one current profile location;
leave the existing Secret records in place.

`tau provider add [KIND]` accepts exactly `chatgpt`, `chat-completions`,
`responses`, or `openrouter`; without `KIND` it presents those same choices in
a picker. API-key profiles explicitly select direct masked entry, a named
secret, or (only for keyless/local-compatible backends) no key. Existing
configured names resolve eagerly. The named-secret picker separately offers
`Enter secret name for deferred binding…`; this intentional deferred path accepts
any valid source name, including an existing declaration, and writes the
credential-free profile without a Secret record. This supports deploying the
declaration and value later through Nix. The profile stays disabled until a
persistent restart sees the exact authorized declaration and value and
materializes the canonical typed record. An unavailable ordinary existing
selection still fails setup rather than silently becoming deferred. A later
unavailable restart invalidates
its old materialization, omits the profile, and publishes a source-name-only
warning. A bound declaration is
consumed for materialization and is not copied into `Configure.secrets`.
Provider setup/login/removal and startup serialize per configured instance; the exact
startup settings snapshot that selects the source also becomes the immutable
Configure snapshot.
Keyless setup writes only the explicit portable profile. It does not create an
empty or dummy API-key record.

Tau enables its summary compaction fallback for Chat Completions, OpenRouter,
and public Responses models whose configured context window is nonzero. Omit
`local_summary_compaction` to use the generic fallback: the ordinary request's
output-token policy (including zero to omit the limit), and a 256 KiB
output-byte bound. There is no separate default
summary generation cap. The fallback publishes no proactive threshold.

An explicit object supplies independent optional overrides. An empty object is
equivalent to omission:

```json
{
  "id": "local-model",
  "context_window": 32768,
  "local_summary_compaction": {
    "max_output_tokens": 1024
  }
}
```

An explicit `max_output_tokens` overrides the ordinary policy for the summary
request. `max_output_bytes` independently bounds accepted narrative and reasoning
output and defaults to 256 KiB. Explicit
values must be positive; output tokens cannot exceed the model `context_window`,
and output bytes cannot exceed 256 KiB.

Chat Completions summary output-limit hits retain provisional narrative and full
reasoning for another request. Each continuation appends to the same draft;
only the completed assembled summary replaces context. If the continuation is
canonically rejected for context capacity, Tau discards its draft and reasoning
and restarts at the immediately smaller closed original prefix. Independent
byte bounds and deadlines still apply. Each output-limit hit warns in the UI:
check both Tau's request/summary output policy and the server generation limit.

The old duplicate context and serialization-selector fields are rejected with
migration guidance:

```text
remove obsolete local_summary_compaction.context_window_tokens; model context_window is used
remove obsolete local_summary_compaction.serialization_profile
```

Remove those keys and `local_summary_compaction.max_input_bytes`, which is no
longer accepted. Keep `max_output_tokens` or `max_output_bytes` only to override
the defaults. Provider settings changes still require a Tau restart.

Tau lowers the selected immutable cut exactly like ordinary inference: the
same system prompt, tools, ordered history, images, raw tool-call arguments,
route/model fields, and cache controls. Tau appends one harness-authored
`<summary_request>` message in the `System` role after the prefix. The request remains eligible
for prefix-cache reuse, but the provider determines whether it hits the cache.
Tau tries native standalone compaction first for all ChatGPT/Codex models and
uses its ordinary-prefix local summary as a fallback. To skip native
compaction, set `"native_compaction": false` in a `chatgpt` or
`forwarded_chatgpt` profile. This setting also disables inline context management
and removes the provider-default threshold. To keep automatic compaction,
configure a threshold or reserve. The private wire has no supported remote
output-token cap or
`local_summary_compaction` override object; the 256 KiB narrative/reasoning
acceptance bounds and existing WebSocket resource limits are not a remote
generation cap.

Any returned tool call rejects compaction and executes nothing. Tau accepts
exactly one nonempty bounded assistant final text, discards separately bounded
reasoning and opaque replay items, and rejects every other semantic item. The
harness stores the exact final text once as a `ToolData` checkpoint, without
a wrapper or supplement. It adds the `compaction_recap` frame only when sending
the recap to the model. Events after the immutable cut
remain suffix history, and live/cold replay reuse the committed checkpoint
without another model call. Ordinary default-on durable provider debug capture applies.
Tau does not infer token fit from byte limits. The object controls only its
declared resource/output bounds; without an exact token threshold it does not
proactively schedule. Compaction does not rewrite the ordinary input prefix.
Empty, unsupported,
truncated, or over-limit summaries fail the durable transaction without fallback
or resend.

`tau-provider-responses` implements the public `/responses` protocol over
API-key HTTP/SSE or WebSocket for the `responses` profile. The
`tau provider add` picker labels these kinds `OpenAI-compatible Chat
Completions` and `OpenAI Responses API`.
Responses profiles require a base URL, explicit models, and a `transport` value
spelled `sse` or `websocket`; omitted values from older profiles mean `sse`.
By default, Tau sends standalone tool data as enveloped user messages. Set
`standalone_tool_outputs: true` on a `responses` profile only if its endpoint
accepts named `function_call_output` items without a `call_id`. Real tool
results keep their call IDs in either mode.
For API-key profiles, the wizard first selects `Enter API key now`, `Use named
secret`, or `No API key` where keyless operation is supported. Existing
declarations appear before `Enter secret name for deferred binding…`; selecting
that separate choice accepts any valid name, including one already declared.
With none configured, Tau opens that explicit deferred-name prompt directly.
Only direct entry opens the masked value prompt. It asks for transport after the
endpoint, API-key authority, and models. It
preselects WebSocket only for the exact official
`https://api.openai.com/v1` base URL and otherwise preselects SSE. Tau does not
infer endpoint support at runtime or discover models. Every turn sends the complete typed
Responses transcript. It supports assistant text, completed reasoning items,
and Function tools. Plain `reasoning_text` uses the existing `show-thinking` UI
behavior. Opaque, summary-only, and encrypted reasoning is retained without a
display projection. The complete validated reasoning item is replayed verbatim;
malformed reasoning remains unsupported.
The backend preserves assistant-message, reasoning-item, and Function-call
replay sidecars. It deliberately omits `previous_response_id`, `store`,
hosted/custom tools, image/file inputs, and public compaction. Existing
`openrouter` profiles remain Chat Completions profiles.

### GPT-6.1 Terra

Select `chatgpt/gpt-6.1-terra` (or your ChatGPT namespace) for Function/Custom
tools, native image tool results, and standalone compaction.
Standard allows parallel direct calls; exclusive code mode uses Lite.
Tau keeps `gpt-6-sol` as the default and preserves existing role choices.
Private effort choices are `low`, `medium`, `high`, `xhigh`, and `max`.
Tau does not advertise `ultra` delegation for this model.

Tau applies its shared local budget to Terra: 1,050,000 total tokens,
997,500 effective input tokens, and 128,000 maximum output tokens.
These limits do not establish private-route capacity. The October 27, 2026
upstream Codex catalog selects a 500,000-token default and lists an
872,000-token maximum. The provider may reject larger private requests.
The public API documents a 1,050,000-token window and 128,000 output tokens.

For public API coding, use a `responses` profile with the tested
[Terra 6.1 model entry](../crates/tau-ext-provider-builtin/fixtures/provider-models/gpt-6.1-terra.json).
Public Responses also supports effort `none`, which the private catalog omits.
The official Chat Completions endpoint does not support Terra tool traffic;
Tau suppresses tool capabilities and rejects tool history there, as for Sol.
Tau's equivalent API estimates per million tokens are `$1` ordinary input, `$0.05`
cached input, `$1.25` 30-minute cache writes, and `$5` output. These exclude
long-context, retention, service-tier, and regional adjustments.

Sources: [OpenAI model documentation](https://developers.openai.com/api/docs/models/gpt-6.1-terra)
and [audited Codex catalog](https://github.com/openai/codex/blob/19d730175f68d56aba23eae6c765b4e133299069/codex-rs/models-manager/models.json).

### GPT-6.2 Astra and Sol

Use `:model chatgpt/gpt-6.2-astra` or `:model chatgpt/gpt-6.2-sol`,
substituting your ChatGPT provider namespace if needed. Tau keeps the
`gpt-6-sol` default and existing role selections unchanged. Adding these entries does not activate them in running
sessions or establish account entitlement.

Both entries have a documented 1,050,000-token total window, a 922,000-token
input cap, a 128,000-token output cap, and `low`, `medium`, `high`, `xhigh`,
and `max` reasoning levels. Neither accepts `none` or `minimal`. Standard short-context
input/cached-input/cache-write/output estimates per million tokens are
`$8`/`$0.40`/`$10`/`$40` for Astra and `$2`/`$0.10`/`$2.50`/`$10` for Sol.
These are API-equivalent estimates, not subscription billing.

The private route supports WebSocket inference, Function/Custom tools, image
input and image tool results, and standalone compaction. Standard
supports parallel direct calls and hosted search; exclusive code mode uses Lite. The November 17, 2026 audit of
[Codex main `c08843a5bd`](https://github.com/openai/codex/tree/c08843a5bd16de5524129b2f4270490447991984)
found no exact GPT-6.2 entries. Image support combines the official exact-model
image-input documentation with Codex's generic modality-gated `view_image`
function-output contract. This is source evidence, not live entitlement testing.

For public API coding, configure a `responses` profile and use the tested
[Astra entry](../crates/tau-ext-provider-builtin/fixtures/provider-models/gpt-6.2-astra.json)
or [Sol entry](../crates/tau-ext-provider-builtin/fixtures/provider-models/gpt-6.2-sol.json)
in its `models` array. The generic adapter exposes text and Function tools.
On the official Chat Completions endpoint, both models are text-only for tool
traffic: Tau omits tool controls and rejects historical tool traffic locally.
Compatible proxies retain their configured contracts.

Sources: [Astra model page](https://developers.openai.com/api/docs/models/gpt-6.2-astra),
[Sol model page](https://developers.openai.com/api/docs/models/gpt-6.2-sol), and
[migration guide](https://developers.openai.com/api/docs/guides/latest-model).
The guide warns that prefix edits can discard retained reasoning; preserve the
conversation prefix and append new instructions where possible. This catalog
change does not redesign Tau's prompt materialization or compaction.

### GPT-6.1 Sol

Select `chatgpt/gpt-6.1-sol` (or your ChatGPT namespace) for Tau's existing
private coding-agent workflow: Function/Custom tools, parallel calls, and
standalone compaction. Adding Sol 6.1 does **not** change the
default `gpt-6-sol` selection. Its advertised window is 1,050,000 tokens
(997,500 effective input ceiling), maximum output 128,000, and effort choices
are `low`, `medium`, `high`, `xhigh`, `max`—not `none` or `minimal`.
The private route uses Lite in exclusive code mode and Standard otherwise. Tau does not
advertise inline compaction, phase, or verbosity controls for this
exact model pending private-route evidence.
The built-in provider can resolve typed prepared-image references through the
existing Blob channel for inference, compaction and cache prewarm. Its bounded
process-local cache holds verified encoded bytes, not model tokens or embeddings;
confirmed absence produces an unavailable marker in the tool result for that
request. Corruption or failed access stops the request before model submission.
Upstream image limits remain unchanged. Durable persistent invocations use
references when scoped storage authority is ready; ephemeral/memory-only or
not-yet-ready invocations stay inline. Text-only routes omit
historical images without fetching them. See [blob backup and compatibility
requirements](blobs.md#prepared-image-history-and-backups).

Only ChatGPT `gpt-6.3-astra` advertises [audio input](blobs.md#audio-input).
Tau sends results from `read_audio` and the code-mode helper `audio(key)`
as `input_audio` parts in tool outputs, including background completions.

Audited ChatGPT/Codex models support Tau’s blob-backed `view_image` through native
image tool-result blocks, including Sol 6.1 and account aliases such as
`chatgpt-fedi/gpt-6-luna`. Tau's source audit checks upstream model modalities
and Codex's native image function-output encoding, not just public API vision
support; see
[the exact supported models and evidence](../crates/tau-provider-codex/specs/ARCH-tau-provider-codex.md#typed-image-tool-output).
Unknown/experimental IDs remain text-only.
This does not assert live account entitlement, change other provider adapters, or
add a user-image message carrier.

For the public API, create a `responses` profile pointing at
`https://api.openai.com/v1` and use the tested
[Sol 6.1 model entry](../crates/tau-ext-provider-builtin/fixtures/provider-models/gpt-6.1-sol.json)
in its `models` array.
This supplies the window, output cap, legal effort mapping, and four standard
short-context estimate rates. Keep credentials in the existing Secret flow.
The generic Responses adapter supports text and Function tools, not the
upstream model's full image/hosted-tool surface. Public Chat Completions does
**not** support Sol 6.1 tool calling; Tau suppresses tool publication for this
exact model on the official endpoint, omits tool-control fields, and rejects
tool declarations or historical tool traffic locally rather than dropping
history. Use Responses for coding-agent tools.

Sol 6.1 estimates use `$2` ordinary input, `$0.10` cached input, `$2.50`
cache writes, and `$10` output per million tokens. These are not invoice
predictions: requests above 272,000 input tokens charge double input/cache
rates and 1.5× output rates for the **whole request**, and service tiers and
regional processing can also change prices. Tau's scalar base-rate estimate
does not apply those adjustments or infer missing cache-write counters.

### Public Responses transport and effort controls

WebSocket mode opens a fresh connection for each finite attempt and sends one
`response.create` envelope without SSE-only fields. A retry reconnects and
replays the complete local transcript. It never continues from a response ID
whose connection-local cache may have disappeared, never silently switches to
SSE, and never targets the distinct OpenAI Realtime protocol.

Both transports classify only canonical nested
`response.incomplete_details.reason: "max_output_tokens"` as an output-length
terminal. Tau preserves validated partial prose, reasoning, usage, and the
nested response id without retrying the unchanged request. It never executes a
Length-truncated Function call. Only replay-safe plain reasoning without prose
or calls can use the existing one bounded continuation. During standalone
summary compaction, the partial response remains durable non-context accounting
data; Tau never installs it as the replacement window or retries it
automatically. Other incomplete reasons remain provider failures.

Each `responses.models[]` entry may set `reasoning_effort.mapping` to describe the
exact reasoning-effort levels and portable cut points its upstream model accepts:

```json
{
  "id": "quirky-model",
  "reasoning_effort": {
    "mapping": [
      {"from": "0.0", "level": "none"},
      {"from": "0.2", "level": "low"},
      {"from": "0.35", "level": "medium"},
      {"from": "0.65", "level": "high"}
    ]
  }
}
```

Omitting `reasoning_effort` publishes the standard full mapping for
`[none, minimal, low, medium, high, xhigh, max]`. An explicit
`reasoning_effort: {"mapping": []}` publishes no reasoning-effort capability.
Existing profiles using `efforts: [...]` must replace that field with the
explicit mapping object shown above. Non-empty mappings must start at `0.0` and
strictly increase both cut points and native levels; every later cut point must
remain below `1.0`.
The harness clamps numeric portable intent only while mapping each prompt to the
published native levels. Disabled selects `none` when available, or the minimum
native level otherwise. Provider-default intent omits the effort selector.
`tau provider add` intentionally omits this field, so new
profiles receive the full default; edit the profile only when a model needs an
override.

`tau-provider-codex` implements the private ChatGPT OAuth/Codex Responses
contract. Ordinary inference is WebSocket-only: it has no HTTP/SSE selector or
fallback. HTTPS remains in that backend for OAuth and `/wham/usage`. The adapter
supports Standard Responses and selects Lite in exclusive code mode for supported models.
It supports Function and Custom tools, response-id chaining,
prompt caching, pool/prewarm reuse, opaque replay items, and provider-owned
reasoning state. It is not a public API-key OpenAI Responses client.

`agents.web_tools` is inherited through agent defaults, role groups, roles, and
selected profiles. Named candidates merge by name and select once, in
`(priority, name)` order, when a prompt is materialized. Capable ChatGPT/Codex
Standard Responses routes default to cached hosted `web_search`. Direct
private Codex Lite routes default to standalone `web_search` inside `exec`.
Other routes, including forwarded Lite, use `websearch_hybrid_search` when
eligible. `websearch_hybrid_fetch` remains external.

Standalone search keeps Lite framing and sends one separate POST to
`codex/alpha/search` using the selected ChatGPT account. With exclusive Python, use
`wait(tools.web_search(query="release notes"))`, then use `open` with a URL
or returned reference ID and optionally one of `lineno`, `find` (text), or
`click` (link number). With a domain allowlist, Tau permits queries only and sends
filters to the provider. Tau sends the command, exact model, settings, token
budget and a stable digest of the session and agent IDs, not conversation
history. Private endpoint availability, commands-only support, billing and
reference retention are not guaranteed. Cancellation stops local waiting;
it cannot undo a remote request. Standalone calls never retry automatically.

When Tau selects native search, it exposes the generic `external` candidate
as `web_search_external` if the candidate is enabled and authorized. Set
`provider` to choose an adapter, or omit it to use the normal rotation.
Tau applies the role grants for `web_search` before renaming the tool.
Neither a native failure nor a model switch sends a query to another service.
Successful ordinary searches identify their adapter in the result header;
standalone uses `native`. Treat the body as untrusted web content.
Hosted `web_search` runs inside the provider and may search, open a page, or find
text within a page. Tau shows `web_search …` while the activity is in progress.
Tau shows the recognized action and any query or URL as soon as the provider
supplies them, typically on completion. A completed row might read
`web_search open https://example.com/ ok`, or `web_search ok` if the provider
supplies no usable details. Tau displays the first nonempty query from a query
list in the header, visibly escapes control characters, and shortens long
targets. Completed rows stay in the current UI session; a cold restart does not
recreate them.
Hosted `web_search` is not an arbitrary-URL extraction tool.
`web_fetch` uses a separate external extractor
pool and is useful when native page access is unavailable, stale, or incomplete,
not a required second fetch after every search result. Neither path guarantees
complete page extraction.
External search shows the submitted query. External fetch shows only
the requested URL's host, keeping URL userinfo, paths, and query secrets out of
its compact display.

`access: cached` means provider index/cache access, not local, offline, private,
or free search. `access: live` permits current external pages.
`context_size: low|medium|high` is qualitative; `null` uses the provider
default. Provider transport retries retain the selected implementation and may
repeat a paid hosted search after ambiguous failure.

The complete role-policy shape is:

```yaml
agents:
  web_tools:
    # absent inherits; null removes an inherited restriction; [] denies all web
    allowed_domains: null
    search:
      unavailable: omit # or error before provider delivery
      candidates:
        native:
          enable: true
          priority: 10
          kind: model_provider
          access: cached # or live
          context_size: null # provider default, low, medium, or high
        standalone:
          enable: true
          kind: tool
          tool: codex_search_PROVIDER
        external:
          enable: true
          priority: 20
          kind: tool
          tool: websearch_hybrid_search
    fetch:
      unavailable: omit
      candidates:
        external:
          enable: true
          priority: 20
          kind: tool
          tool: websearch_hybrid_fetch
```

`codex_search_PROVIDER` resolves to one account-specific internal name.
The `standalone` candidate requires `native` to be enabled and uses its access
and context settings. It inherits `native` priority unless you override it.
Disable `standalone` to turn off just the Lite path. The built-in provider needs an unprefixed
tool namespace for logical web search.

Candidate maps merge by name and candidate fields merge individually. `enable:
false` disables an inherited candidate. Tool references must be syntactically
valid, but registration, route support, role authorization, expected aliases,
and enforcement metadata are checked when each prompt is materialized.
`unavailable: omit` exposes nothing when every candidate is ineligible;
`unavailable: error` rejects that prompt before provider delivery. Empty
candidate maps and malformed or contradictory candidate fields reject
configuration.

`allowed_domains` uses lowercase DNS names and includes exact hosts plus their
subdomains. It is not query steering or result post-filtering. Hosted search
uses provider-side filters only on routes advertising that control. Ordinary
search requires an adapter that advertises provider-side per-call enforcement.
The default Exa/Parallel/You pool does not, so restricted external search is
unavailable unless configured Tavily or Firecrawl is present. External fetch
gates only its requested target before extractor contact; redirects and
subresources are outside this control. See
[Security](../SECURITY.md) and the
[websearch extension](../crates/tau-ext-websearch/README.md).

```yaml
profiles:
  live-research:
    agents:
      web_tools:
        search:
          candidates:
            native: { access: live, context_size: high }
  external-only:
    agents:
      web_tools:
        search:
          candidates:
            native: { enable: false }
```

For routine use, choose standard tools or exclusive [code mode](codemode.md).
Enable exclusive code mode with `codemode: true` or a per-model `mode: exclusive`
rule in the harness config. Use hybrid for testing and experiments: it adds
both sets of tool instructions to the prompt, and agents tend to favor one
interface.

Tau selects the Responses mode using the startup policy. When the policy uses
rules, Tau takes the first rule that matches the resolved `provider/model`.
Responses Lite requires exclusive
code mode (`codemode: true` or `mode: exclusive` on the first matching rule)
and one of the
[11 eligible private ChatGPT model IDs](../crates/tau-provider-codex/specs/ARCH-tau-provider-codex.md#responses-modes).
On a [forwarded ChatGPT route](#forwarding-chatgpt-through-nested-shells),
each hop must also grant Lite for that exact model in `lite_models`. Tau uses
Standard in hybrid or traditional mode (`codemode: false` is the traditional
default), or if the route lacks an eligible model or required grant. Remove
`responses_lite_compatibility` from existing profiles; the provider rejects
this obsolete field.

For per-model Lite, update both the Tau harness and the built-in provider
binaries. An older provider falls back to Standard when it receives a rule list.

All roles using the same resolved route share that choice, regardless of
tool grants. Lite has no hosted search or parallel direct calls. A role with
`exec` can start multiple tools in a single Python snippet. Codex exposes
granted `exec` as raw Python in both code modes. Traditional mode has no
built-in Python `exec` tool. Native `apply_patch` stays raw where available,
including in traditional mode. Both tools use Codex-style Lark grammars and accept multiline input
without JSON escaping. Standard can still batch independent Function calls.
Mixing raw calls with Function calls may take an extra round when the
model could have batched the same calls as Function calls. Retries,
reconnects, replay, chaining, credential refresh, and compaction preserve
the startup selection.

An existing opaque-compacted conversation can continue across account aliases
such as `chatgpt/gpt-5.6-luna` and `chatgpt-fedi/gpt-5.6-luna` when both routes
are published by the same built-in provider instance and their frozen private
ChatGPT profiles select the same exact model and effective Responses mode.
Tau replays the original opaque bytes without changing their producing
provenance. This allows an attempt, not a guarantee that the destination account
accepts the ciphertext; rejection leaves history intact, with no stripping or
account fallback. Old windows use the currently accepted source configuration:
Tau does not record historical profile settings. Missing source routes, other
adapters, different models, and different effective modes remain incompatible.
`:model` rejects an incompatible retained replacement before changing the
selected model; admission does not guarantee upstream acceptance.

It lives in `crates/tau-ext-provider-builtin` and is spawned as the built-in `provider-builtin` extension.
It publishes hardcoded ChatGPT/Codex metadata and configured Chat Completions/OpenRouter model metadata before `Ready` during extension startup.
It owns execution for those namespaces and preserves the existing provider execution event semantics for streaming, tool calls, usage, and retries.

ChatGPT profiles fetch the bounded full account quota snapshot from `/wham/usage`
and merge sparse in-band WebSocket `codex.rate_limits` observations. Quota
telemetry is best-effort, starts after provider `Ready` in incremental
background rounds, and never delays inference or consumes prompt retry budget.
The two-cell widget fills horizontally to show remaining weekly quota and uses
color to show schedule position when the selected model's provider publishes
quota current state. It shows `▁▁` at zero and rounds positive values upward in
6.25-percentage-point steps from `▏ ` to `██`. Half remaining is `█ `, and
50.01% is `█▏`; a blank right cell still displays the widget background.
Themes can set that background with `"status.quota": { bg: "#303030" }`.
Built-in dark themes use `#303030`; the light theme uses `#e0e0e0`.
The existing `status.quota.under`, `status.quota.aligned`, `status.quota.over`,
`status.quota.danger`, and `status.quota.unknown` styles independently control
pacing foregrounds and keep their previous defaults. For example,
`"status.quota.aligned": { fg: "cyan" }` changes the aligned color.
Tau uses neutral `?` when weekly state is absent, unbound, stale, expired,
or timing-untrusted. It never guesses a colored claim from a default or sole
account pool: colored state requires a fresh in-band binding of the exact
`ModelId` and trustworthy weekly timing, and expires rather than locally resetting
when the server reset boundary passes. After quota state is cleared, an empty
capability snapshot remains replayable for the running harness so both live and
late clients show neutral unknown.

When a model stops inside its thinking block (`incomplete_thinking`), Tau
retries once without congestion backoff. A second consecutive occurrence
ends the request. Tau counts any usage reported for both generations.
Other retryable inference failures have no attempt-count or elapsed-time
limit during the running session. Standalone compaction retries pre-output connection failures
in five-attempt bursts, waiting one, two, four, then at most five minutes between
bursts. It retains the same logical transaction until success or cancellation, without
occupying a provider worker or requiring an agent timer. Later trusted provider
delays still apply. Other transient compaction failures stop at the fifth total
attempt; changing failure class after a transport burst does not reset that limit.
Invalid output and errors after semantic output do not gain retries.
Use `:retry` to release a parked retry early, or cancel to stop.
After a restart during backoff, Tau pauses interrupted compaction. Recover
explicitly with `:compact` or authorized `agent_compact`. Existing terminal
failures also require explicit recovery; deploying this policy does not revive
them.
Transport/server failures, throttling, usage windows, billing/quota/credits,
reloadable auth/configuration, and unknown remote inference failures remain pending until
success or cancellation. A narrowly proven deterministic unchanged-request
failure closes immediately for either operation.

Retry delays do not occupy a bounded provider worker or retain a materialized
prompt. The harness parks content-free retry obligations, applies a jittered, class-specific
Fibonacci cadence (up to about thirty minutes for persistent failures), honors later
trusted reset/`Retry-After` hints for other failure classes, and shares cooldowns
by configured provider profile. Usage-window reset estimates remain informational
because the user or provider may restore access early; Tau continues probing on
the bounded persistent-failure cadence. Retry status is visible and says how to
cancel. Profiles and credentials are resolved again before an attempt becomes
ready. Each attempt receives a fresh prompt ID. Ordinary retries materialize the
latest eligible conversation context, so newly arrived messages and tool
results can reach the next attempt. Standalone retries keep their original
fixed compaction cut.

The failed-attempt boundary and exact ordinary successor obligation are durable.
Cold replay restores that known failure debt and cadence before fresh admission;
it does not turn an unknown in-flight outcome into an observed failure.
Interrupted dispatches still follow the existing dispatch-uncertainty recovery path.
Shared cooldowns, private credential anchors and permanent OAuth rejection
suppression are process-local. Within one provider process, an
unchanged credential generation is sent once after a permanent rejection;
credential/profile change permits a new attempt, and restart may probe once
again. A failed preemptive refresh can use only an access token that remains
valid; an expired bearer is never used. The logical prompt keeps its existing
slow authentication retry cadence.
A canonical provider HTTP 401 overrides local expiry once for the exact
credential generation. Tau reloads and, if needed, forces one refresh; it does
not automatically replay the prompt with the same rejected access token after
that recovery fails. Refresh accepts omitted token replacements, derives any
replacement access-token expiry from its JWT `exp`, and publishes or adopts a
CAS winner only when its ChatGPT account identity matches the pinned account.
Missing or inconsistent identity fails closed.
`:retry` claims the existing successor without resetting the episode's failure
count. Acceptance means the harness has claimed the retry, not that credential
preparation or remote dispatch has completed. It initially bypasses a shared
cooldown for only the selected prompt. A
successful terminal response from that probe invalidates the exact cooldown it
tested and wakes same-profile peers with stable anti-herd jitter. Error,
cancellation, stale probes, and best-effort quota display updates do not clear
inference cooldowns.
It publishes `chatgpt/*` only from auth named `chatgpt`; there is no `openai-codex` compatibility alias.
WebSocket-capable ChatGPT/Codex Responses models remain on WebSocket: retryable
WS failures return to the shared logical-prompt scheduler, and terminal WS errors are
surfaced instead of silently falling back to HTTP/SSE.
Fresh setup emits a fixed content-free connecting status, and the
DNS/TCP/TLS/WebSocket upgrade is cancellation-aware and bounded to 30 seconds.
Timeout is classified as retryable transport work; failure or cancellation
releases the same-key pool reservation.
Best-effort prefix prewarm is capped and supervised outside the provider event
loop. Matching prompt work, cancellation, shutdown, and mutable-profile rotation
wake it. The upgrade and prewarm response each have a 30-second bound, and a
canceled or invalidated worker cannot reinstall its socket.
Only the same socket and exact profile/mode/cache identity may use a successful
prewarm response id. The real request must retain the warmed lowered input as an
exact prefix; a changed fingerprint, divergent prefix, stale generation, or
invalidation discards the anchor and sends full context.
The known ChatGPT GPT-5.6 Sol/Terra/Luna, GPT-6 Astra/Sol/Luna, and GPT-6.1
Sol/Terra models share Tau's 1,050,000-token total-window default and 997,500-token
effective input ceiling. These are local budgeting defaults, not verified
private-backend capacities; unknown and legacy models retain the conservative
272,000-token total and 258,400-token effective fallback.
For GPT-6.3 Astra, the upstream Codex client defaults to 272,000 tokens. Tau
uses the pinned Codex catalog’s configurable maximum of 872,000 tokens and
sets the effective input ceiling at 95 percent of that window (828,400 tokens).
This is Tau’s model budget, not a measure of live capacity across accounts.
GPT-5.6 models include `max` among their reasoning choices.
GPT-6 Sol and Luna publish a 128,000-token output capability and the documented
`none` through `max` reasoning choices except `minimal`.
Standard mode publishes and requests parallel direct tool calls; Lite
compatibility publishes its one-call limit. On eligible older Standard models,
`context_management` asks the server to compact during ordinary inference,
outside Tau's standalone requests. Tau tries native standalone compaction by
default for every Codex model in either mode. The default
threshold is 90 percent of the raw window, capped at the input limit
(922,000 for GPT-6.2). Named policies such as `100k` at `outer_turn_finished` may compact earlier.
Native manual and threshold-driven compaction use a fresh ordinary
Responses WebSocket request with the full window and a final
`compaction_trigger`. A successful response installs only the one validated
opaque provider compaction item; Tau does not copy items from the compacted
prefix back into the replacement. The harness preserves the exact ordered
post-cut suffix, including facts accepted while compaction runs. A
definitive native-route rejection before semantic output selects one local
summary attempt in the same transaction and clears only that generation's
native default threshold. Configured numeric thresholds and reserves still
trigger; no numeric provider default means no default boundary. Known native
absence goes directly local, and identity rotation permits one fresh serialized
native probe. Local attempts do not repair transparently, and neither cancellation
nor failure after native content permits fallback. Arbitrary external provider
extensions still own their standalone lowering: the harness cannot synthesize
an implementation for an extension that rejects the operation.
After setup, ChatGPT/Codex inference uses WebSocket exclusively with a separate
application-message idle watchdog, defaulting to five minutes. To wait longer
for delayed model output, add this top-level setting to the existing credential-free
`kind: chatgpt` provider profile:

```json
"application_idle_timeout_secs": 900
```

The profile lives at
`$XDG_CONFIG_HOME/tau/providers/<extension>/<provider>.json` or
`$XDG_STATE_HOME/tau/provider-state/<extension>/<provider>.json`. Edit the existing source; do not create a duplicate config/state
profile. Nix-managed, read-only config profiles are supported. This is a provider
profile setting, not a `harness.yaml` key. It is captured at startup; changing it
requires a Tau restart. Omission keeps 300 seconds. Values must be integer seconds
from 1 through 4294967295; zero, null, fractional and overflowing values fail profile
validation. The setting applies only to ordinary Codex inference, not public
Responses, connection setup, prewarm, or standalone compaction.

The watchdog resets when the turn owner consumes a complete Text application
message, including lifecycle/metadata JSON, before semantic parsing. WebSocket
Ping/Pong never reset it or count as model progress. This is a silence limit,
not a total attempt-duration cap. Longer values retain the same request through
longer quiet periods but also delay failure/retry when a server is genuinely
stuck; cancellation and existing retry/repair policy remain unchanged.
If upstream goes quiet, Tau
aborts the attempt and schedules the still-required logical prompt with transport, prompt id,
elapsed/idle timing, configured idle timeout, whether partial output had already
arrived, and read-source details where available.

The existing `Codex WS envelope ended` operational INFO summary includes the
effective application-idle limit, received Ping/Pong counts and last-seen ages,
first application receive/consume and semantic timings, last sampled consumed
message's receive age, and maximum read-to-consume delay. Receive means Tungstenite made
a complete message available, not network arrival; semantic times describe parser
acceptance. Timings are process-monotonic milliseconds from envelope start or
ages at summary emission. A missing value means no qualifying observation.
The existing `last_frame_ago_ms` measures application consumption, not heartbeat
receipt. Control counts describe received frames only, not sent pings or matched
exchanges. They are envelope-local and do not observe pooled idle time or a
post-terminal tail. Backpressure on the existing one-message lane can delay
further reads, so absence of observations does not prove absence on the network.
Observation state is constant-size, counters saturate, and no heartbeat payloads,
new per-frame logs, queues, tasks, journals, or public progress events are added.

One finite Codex attempt may spend one immediate WS repair for an exact
stale-chain/connection-limit failure or dead socket, but only before semantic
model output. The first request-send time is reported once and received bytes
remain cumulative across that repair. After assistant, reasoning, tool, or opaque
output begins, Tau never silently replays and splices the turn: it clears
tentative output and returns the typed result to the extension-owned logical
retry policy. Canonical provider status/codes, not provider prose, authorize
repair and retry classification.

## Summary

- providers are normal Tau extensions
- provider extensions publish models and execute prompts
- the harness routes prompts directly to the selected role's resolved model owner
- execution events should be `provider.*`, not `agent.*`
- the harness owns roles, selection, sessions, and tool routing
- provider state belongs to providers
- the UI should not resolve providers itself

### Watcher-visible provider work

Provider retries carry closed structured categories, saturating attempt counts, and approximate bounded delays independently of human UI prose. After validating prompt ownership, the harness owns the current per-agent/turn/prompt snapshot and session-local watcher fanout. Live delivery is limited to first category, category/phase changes, and terminal failure; same-category storms only refresh the late-watch snapshot. Enabling or re-enabling returns current sanitized state and emits an initial client snapshot without prompting the model. Durable live facts replay as transcript context without re-fanout; disable, prune, and session change stop delivery. Raw provider bodies, status text, errors, headers, account data, secrets, and prompt content never cross this boundary.
### Model-callable standalone compaction

The `compact` and `agent_compact` tools are separate opt-ins. Both require the
exact selected model and live route to advertise standalone compaction. Neither
falls back to provider-inline compaction. Self `compact`
internally uses an asynchronous transaction, but suspends ordinary inference
until it directly delivers and consumes one correlated terminal; that call is
not subsequently waitable. Cross-agent `agent_compact` remains asynchronous and
its original call receives a `tool.background_result` or
`tool.background_error` consumable through `wait`.
## Manual delayed retries

Use `:retry` to run the selected agent's currently delayed provider retry now.
The command applies only while that exact logical prompt is parked in the
provider retry scheduler; it does not resend completed work or start a second
prompt. It overrides the selected job's remaining delay once, including a
server-requested delay, while retaining normal worker concurrency limits and
initially leaving other delayed jobs untouched. A validated successful terminal
from that exact attempt clears its matching current shared cooldown and wakes
only peers constrained by that cooldown generation with anti-herd jitter.
## Image generation and editing

ChatGPT profiles declare ordinary function tool `generate_image` for their exact
provider namespace and serving connection by default. Set
`"image_generation": false` and restart the provider extension to opt out. Both
Standard and Lite profiles support the capability. The declaration remains
disabled by default for roles. Enable it for a role with
`enable_tools: [generate_image]`; Tau selects the eligible provider-scoped
backing internally. If a provider instance has a `tool_prefix`, the public alias
receives that prefix too.

Use `{"prompt":"..."}` to generate, or add an ordered `attachments` list
to edit originals. Omitted or empty attachments preserve generation behavior.
The prompt must contain non-whitespace text and fit within 32 KiB. One fixed
`gpt-image-2` generation or edit uses the selected ChatGPT account. This is a paid
or quota-consuming operation, not an entitlement guarantee or a startup probe.
An unavailable/expired account requires authentication; the image operation
does not refresh and replay a failed generation, switch accounts, or use an
API key. No account, model, size, quality, mask or batch controls are exposed.

For example, first call `generate_image` with
`{"prompt":"A green leaf on a transparent background"}`. Then pass its returned
blob reference into another call:

```json
{
  "prompt": "Keep image 1's composition and transparency; make the leaf blue.",
  "attachments": ["KEY_FROM_THE_FIRST_RESULT"]
}
```

Supply 1–5 bare 24-digit lowercase hex blob keys. The `BlobReference`
decoder also accepts plain `tau-blob:KEY` URIs and Markdown autolinks;
brackets are not required. Each occurrence counts in order as “image 1”,
“image 2”, etc.;
there is no automatic recent-image selection. Paths, HTTP/data URLs, OpenAI
file IDs and resized `view_image` previews are not accepted. Actual original
bytes must decode as static PNG, JPEG or WebP. Animation and unsupported or
corrupt media fail locally before provider submission. Each original is limited
to 16 MiB, all originals to 24 MiB, all data URLs including prefixes/padding to
32 MiB, and serialized JSON to 33 MiB. Tau decodes one raster at a time, with
limits of 8192 pixels per axis and 256 MiB per decode. These are Tau resource
policies, not server acceptance guarantees; an exact 24-MiB raw total can exceed the
independent data-URL limit because of prefixes and padding.

Attaching a reference explicitly discloses its complete original bytes, including
embedded metadata, to the selected account's remote image service. A digest
does not establish origin or permission to disclose content. Reads do not renew
blob retention, and a reference in a transcript does not pin its original;
a later edit can fail if that original has expired. Resolution failures never
fall back to generation. Editing follows the official Codex client's
JSON `/images/edits` contract at revision
`695961ee88a2c84c0919814a4345b94a2d10f3ca`; selected-account entitlement and
live edit behavior remain unverified.

Before generation, the provider checks that shared blob storage is
available. Success returns `blob`, `size`, and `mime_type` output headers;
`blob` contains a bare 24-digit lowercase hex key.
The complete original PNG (up to 16 MiB, preserving alpha and metadata) lives
in the harness-wide [blob store](blobs.md), independently of session
lifetime. Pass the returned bare key directly to
`view_image` if the model supports image tool results. Use shell `blob_import(key)`
only when another filesystem tool
needs a private local copy. No inline image or host storage path is returned by
generation.

Generation has a five-minute network deadline and a seven-minute overall
deadline covering availability, input and credential resolution, generation,
and publication. It uses ordinary automatic background, wait, and cancellation
handling. Failures and uncertain completion
never retry generation; cancellation racing blob finalization can leave
an unreferenced original. Four concurrent image calls are admitted per provider
process; excess calls fail busy. Canceled workers and pending `Open` or
`Begin` allocations retain capacity until completion, late cleanup, or transport
closure, so cancel churn cannot accumulate unbounded decoding work or cleanup state.

### Local image command fallback

To offer `generate_image` on local or text-only providers, add a Tool extension
in your harness config and enable `generate_image` for the intended role:

```yaml
extensions:
  local-image:
    suffix: [component, ext-image-command]
    config:
      command: [/absolute/path/to/python3, /absolute/path/to/image_adapter.py]
```

Leave `tool_prefix` unset on both backings (or give them the same prefix).
Tau uses the configured command only if the selected provider has no eligible
native implementation. If neither is available, Tau doesn't expose the tool.
Tau chooses the backend before dispatch. Authentication, command, input,
generation, and storage failures end the call without a retry or backend switch.

The extension runs `command` as fixed argv, without a shell, in a fresh private
directory. The extension appends `output.png` as the first argument after the
configured argv, then one relative input filename per attachment in request
order, including duplicates. Each input file contains the original bytes,
including metadata. The extension sends the exact UTF-8 prompt to stdin without
adding a newline.

With no input filenames, generate an image. If your adapter only supports
editing, exit nonzero when there are no inputs. On success, write a single
static PNG to `output.png` (at most 16 MiB and 8192 pixels per axis) and exit
zero.

The extension discards stdout and stderr. The child inherits no environment variables;
use absolute program paths and configure any model or cache paths in the
wrapper. Use a trusted foreground command: it runs with the extension's OS
permissions. The 7-minute call deadline includes input reads and publication;
while the extension is running, cancellation stops the local command group.
Work the adapter sent elsewhere may continue. Forcibly killing the extension
can leave the adapter running and its private directory on disk.

Use this Python adapter with Pillow to smoke-test your setup. It starts with a
navy canvas, tiles any supplied originals in order, and adds the prompt as a
caption. Replace it with your renderer for model-based generation.

```python
import sys
from PIL import Image, ImageDraw

out, *inputs = sys.argv[1:]
canvas = Image.new("RGB", (256 * max(1, len(inputs)), 256), "navy")
for i, path in enumerate(inputs):
    with Image.open(path) as image:
        image.thumbnail((256, 224))
        canvas.paste(image.convert("RGB"), (256 * i, 0))
ImageDraw.Draw(canvas).text((8, 232), sys.stdin.buffer.read().decode("utf-8"), fill="white")
canvas.save(out, "PNG")
```

Try `{"prompt":"first image"}`, then pass the returned blob key in
`{"prompt":"edited caption","attachments":["<returned key>"]}`. The tool
returns the same `blob`, `size`, and `mime_type` fields as the native backend.


## Oversized provider output

If a streaming update is too large to send, Tau suppresses its content and
waits for the final response. If the final response itself cannot fit, Tau
discards it, clears the partial display, and reports an error. Known usage
still counts; Tau does not retry the paid request or run its discarded tools.

## Forwarding a Chat Completions provider

To give an environment access to inference without sharing an API key, configure
a named export on a running `provider-builtin` instance. In the example below,
the receiver on the same harness selects the exact publisher and the
`tau-provider-development` service. It can expose the byte stream through a
private Unix socket for compatible programs.

Forwarding is off by default. Any process that can access the socket can send
data upstream and spend the export's allowance. Use separate environments to
control which processes get access.

```yaml
# harness.yaml; alternatively put extensions under a named profile
extensions:
  core-shell:
    config:
      forwarded_providers: [provider-builtin/development]
  provider-builtin:
    config:
      forward:
        development:
          protocol: chat_completions
          models: [example/model-a, example/model-b]
          limits:
            scope: provider_generation
            concurrent_requests: 4
            max_request_bytes: 1048576
            max_output_tokens: 16000
            rates:
              - {window: 1m, requests: 20}
              - {window: 1h, requests: 200, output_tokens: 250000}
              - {window: 24h, requests: 1000, output_tokens: 1000000}
```

Use exact IDs from one existing `chat_completions` profile per export.
`example` is the private profile name; only `model-a` and `model-b` are public.
Configure up to eight exports. Names must be valid provider names using ASCII
letters, digits, `_` or `-`; the service name must fit 128 bytes and the public
descriptor 4096 bytes. Use keyless or stored API-key credentials. A missing or
changed credential binding withdraws the service; restart the publisher to bind
again. Use a plain route without extra body fields, hosted capabilities, effort
overrides, prompt-cache options or vendor-specific cache counters. Tau forwards
requests without API translation or Codex OAuth.

### Using a forwarded provider from the shell

Set `extensions.core-shell.config.forwarded_providers` to a list of up to eight
`publisher-instance/export` selectors. The receiving shell watches for exact
matches, including publishers that start later. Each export's public name
doubles as its profile name. There are no aliases, and names must be unique
under ASCII case-insensitive comparison.

With forwarding enabled, the shell sets `TAU_FORWARDED_CONFIG_DIR` for both
model and user commands. It points to a private directory on the shell
extension's host that stays at the same path as publishers come and go. Any
process that can reach a socket shares its grant. The shell accepts up to 40
concurrent connections per export and 96 in total. A burst can hit the broker's
limit of 32 pending opens per publisher across all exports first.

If the variable is unset, forwarding is disabled. If `endpoints.json` contains
an empty object, no exports are attached. If a selected export stays absent,
check both extension configurations and logs. Older harnesses without named
socket support reject configurations that enable forwarding.

```sh
: "${TAU_FORWARDED_CONFIG_DIR:?enable forwarded_providers first}"
sock=$(jq -er '.development.unix_socket' "$TAU_FORWARDED_CONFIG_DIR/endpoints.json") || exit 1
tau --harness-config-dir "$TAU_FORWARDED_CONFIG_DIR" provider list
```

For Chat Completions v1, Tau writes a standalone keyless profile at
`providers/provider-builtin/development.json` in this directory. The profile
points to an absolute Unix socket path; `http://localhost/v1` serves only as the
HTTP URL. Other protocols can expose a socket without a Tau profile. Select
the configuration and model explicitly. Reload the profile when the export is
replaced: the old profile points to a retired socket. Use the directory only
for discovery. If your launcher changes the command's mount namespace, it must
preserve access to the paths.

You can run a different Tau build, try a new prompt with [nested `tau exec`](cli-exec.md#nested-runs), connect
a local editor assistant, test a streaming client or compare models from a
script. These clients can use the forwarded service without the publisher's
credentials, account configuration, or harness runtime sockets. The grant
applies to the entire receiving environment. Run untrusted software in a
separate environment.

### Forwarding ChatGPT through nested shells

Choose which models to export from one standard ChatGPT OAuth profile. If
`private` is the account profile, configure the publishing Tau like this:

```yaml
extensions:
  provider-builtin:
    config:
      forward:
        bench:
          protocol: chatgpt
          models: [private/gpt-5.6-sol]
          limits:
            scope: provider_generation
            concurrent_requests: 16
            max_request_bytes: 16000000
            rates: [{window: 1h, requests: 5000}]
  core-shell:
    config:
      forwarded_providers: [provider-builtin/bench]
```

In the publisher's shell, wait for
`$TAU_FORWARDED_CONFIG_DIR/providers/provider-builtin/bench.json`. Start a
child Tau with `--harness-config-dir "$TAU_FORWARDED_CONFIG_DIR"` and its own
state, cache and runtime. Select `bench/gpt-5.6-sol`.

To forward that model to another shell, pass the child Tau a
`--harness-config-file` with the YAML above, changing the export name to
`inner`, `models` to `[bench/gpt-5.6-sol]` and the shell selector to
`[provider-builtin/inner]`. In the child's shell, use the new
`$TAU_FORWARDED_CONFIG_DIR` and select `inner/gpt-5.6-sol` in the next Tau.
At each level, use the profile from the immediate parent's shell. The
re-export carries the Lite grant for the models it exports, regardless of
whether the intermediate Tau uses code mode. Reload the generated profiles
after socket replacement.

At each hop, the relay pairs each client WebSocket with a dedicated upstream
WebSocket. Only the account owner authenticates and refreshes credentials.
Credential rotation retires existing pairs, even during a normal OAuth
refresh on the same account. Losing the account withdraws the service.
The client handles retries and repairs. Use normal service
tier and local tools only. The relay preserves response IDs, cache identity
and native items while filtering account quota events and raw errors. Clients
share access to the account under a cooperative grant, without isolation.

Each publisher checks and meters every `response.create` against its own
limits, including repairs and prewarm. Use the Chat Completions window and
concurrency ranges, set a positive JSON byte limit of up to 16,000,000, and
omit `max_output_tokens` and `output_tokens`. Token totals and sample counts
come from reported usage. Missing figures are unknown, and there is no price
estimate.

Use the same management API at each hop. A scope in an upstream profile
covers all traffic through that profile, regardless of downstream scopes.
Every descendant shares its ancestors' budgets. A relay can hit a parent
limit before its request reaches ChatGPT. The publisher reports throttling
as a WebSocket error with retry advice. Idle sockets count toward connection
limits, not request limits. Each export allows up to 32 WebSockets and 40
streams (including management streams). Each shell allows up to 96 streams.

### Receiving a ChatGPT WebSocket service

Upgrade the projecting shell before or alongside the publisher. An older
shell rejects descriptors containing `lite_models` before it writes a profile.

For a `chatgpt` v1 descriptor, the shell writes a keyless `forwarded_chatgpt`
profile for the ChatGPT models the descriptor lists. The client connects
only over the Unix socket and upgrades `http://localhost/v1/codex/responses` to a
WebSocket. To use a scope, make a private copy of the generated configuration
directory for the benchmark client. In that copy, set the profile's `base_url`
to `http://localhost/scopes/<id>/v1`.

Clients can send `thread-id` or `session-id` headers on the WebSocket upgrade.
Tau sends both. The relay prefers a nonempty ASCII thread ID, falls back to
the session ID, and assigns a fresh ID to the socket if neither is usable.
It sets both upstream headers to the chosen ID and builds the upstream
handshake without forwarding caller credentials or other caller-supplied
headers.

The relay checks each `response.create` against the export's model grant,
Lite entitlement, normal service tier, local tool declarations, and
per-export limits. If the request includes a routing hint, the hint must
name the exact model requested and omit any tier override. The relay
forwards accepted text unchanged. Clients can omit Tau metadata and need
not match `prompt_cache_key` to an upgrade ID. The backend validates the
prompt and other request options, including `store`.

Every exported model supports Standard. The optional `lite_models` list
grants Lite by exact model ID. Each hop must include that ID for a receiving
Tau in exclusive code mode to select Lite. A re-export can narrow the list
but cannot add models to it. Without the exact grant, the receiving Tau uses
Standard. Granted `exec` calls use raw Python in both code modes regardless
of the Responses mode.

For a raw + Lite benchmark, upgrade every publisher and shell and start a
fresh session. Check that `providers/provider-builtin/bench.json` under
`$TAU_FORWARDED_CONFIG_DIR` lists `gpt-5.6-sol` in `lite_models`. In the benchmark
harness, select `bench/gpt-5.6-sol`, set `codemode: true`, and grant `exec` in
`agents.enable_tools`. Check the first `response.create` for the Lite metadata
marker and a custom `exec` in the developer `additional_tools` item. Older
clients reject `lite_models`. To run a Standard baseline with an older client,
remove that field from a private copy of the profile and keep the same socket
and model.

The client keeps native request and event handling, pooled connections, response
chains, and the usual Codex retry and compaction policies. The receiving Tau runs
tools. Each retry or prewarm can consume the grant again. The client uses no
local account, quota probes, hosted tools, or HTTP fallback. Use a publisher
that serves `chatgpt` v1; the Chat Completions export above cannot serve it.

### Chat Completions client contract

The shell continues sending the response after the client half-closes its
write side. On Linux and Android, the shell detects a subsequent full
disconnect even if the provider sends no data. On other Unix hosts, the shell
may detect the disconnect only on a response write, provider timeout, or
export withdrawal.

Use HTTP/1.1 with Content-Length, one request per connection. Omit auth and
compression. The provider owns the upstream URL, Unix or network transport,
proxy policy and credentials. It never forwards arbitrary client headers.

```sh
curl --unix-socket "$sock" http://localhost/v1/models
curl -N --unix-socket "$sock" http://localhost/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"model-a","stream":true,"messages":[{"role":"user","content":"Hello"}]}'
```

`GET /v1/models` lists the export. `POST /v1/chat/completions` requires
`stream: true` and one choice. Use text or typed text parts, local function
schemas, assistant calls and tool results. Function deltas return to the client;
only the client can run those tools. Sampling supports `temperature`, `top_p`,
`seed`, `stop`, `frequency_penalty` and `presence_penalty`. The selected
compatibility flags govern `parallel_tool_calls`, `tool_choice` (auto, none or
required), reasoning replay, `reasoning_effort`, `stream_options.include_usage`
and `max_tokens` versus `max_completion_tokens`. If the client omits the output
bound, the proxy supplies one. It rejects values above the smallest positive
cap among the export, provider and model. Use an upstream that enforces its
advertised token limit. The input bound measures bytes. The proxy rejects
unsupported options, images, remote files and hosted actions.

Each admission allows at most one upstream dispatch. Client retries are new
requests. No forwarding traffic creates parent prompts or debug captures.
The proxy relays supported SSE deltas and usage, filters vendor metadata and
returns generic errors. Treat an incomplete stream without `[DONE]` as failed.
Allow for mediation and latency when benchmarking. The listener accepts up to
40 concurrent connections per export. Headers are limited to 16 KiB and
64 fields; the entire request must arrive within 15 seconds. SSE events are
limited to 1 MiB; response writes have a 30-second timeout. Forwarded work
has a ten-minute deadline.

### Forwarding scoped Responses

If the same upstream serves stateless HTTP Responses and enforces
`max_output_tokens`, add `responses: true` next to `protocol: chat_completions`
in the export above. The same socket serves `POST /scopes/<id>/v1/responses`
under the existing grant, with no unscoped route. The provider sends Responses
to `<base_url>/responses` with the same credential, model list, limits,
transport and accounting as Chat Completions. The generated profile remains
Chat Completions. The option defaults to false and is invalid for `chatgpt`.

```sh
id=$(curl -fsS --unix-socket "$sock" -X POST http://localhost/tau/v1/scopes | jq -er .id)
curl -N --unix-socket "$sock" "http://localhost/scopes/$id/v1/responses" \
  -H 'Content-Type: application/json' \
  -d '{"model":"model-a","stream":true,"input":"Hello"}'
```

Send `stream: true` and full text history. The route accepts `instructions`,
text or message input, plain reasoning replay, flat function definitions,
function calls and string results. Model compatibility controls `tool_choice`,
`parallel_tool_calls` and `reasoning.effort`. Tau inserts the output cap if
absent and rejects zero or excessive values. It sends `store: false` and
strips Codex client metadata, cache keys, summary and encrypted reasoning
requests. Stored chains (`previous_response_id`), images, hosted tools,
remote references and arbitrary options are unsupported.

Tau streams projected Responses events over SSE. On success, look for
`response.completed` with status `completed`, rather than `[DONE]`. A failure,
incomplete status or malformed stream can close the connection early. Only a
successful terminal with valid usage releases unused output tokens.
See [Renference](renference.md#nested-codex) for a nested Codex example.

### Enforcement and measurement

For a Chat Completions export, all models, connections, clients and
measurement scopes share the same rolling windows, and each request must
meet every window's limits. Use 1–8 windows of 1 second to 31 days
(integer `s`, `m`, `h` or `d`), each with 1–100000 requests and optionally an
output budget at least as large as `max_output_tokens`. Choose concurrency
1–32 and a positive body limit up to 4 MiB. Requests age from admission. The
provider holds the requested maximum throughout inference, even across window
boundaries. After settlement, the output charge expires separately in each rate
window, one window duration after settlement (60 seconds in a `1m` window).
Missing terminal usage, cancellation and ambiguous failure retain at least the
maximum.
If the export runs out of capacity, the proxy returns 429 with `Retry-After` in
seconds. Check again after that interval; active work may still hold capacity.

`provider_generation` means **restarting the publisher or harness resets both
allowances and measurements**. Separate publishers and exports have independent
budgets. Reconnecting a client, opening a scope, deleting one or taking a new
snapshot never refills an allowance. Management calls and model listings consume
no inference quota.

Use `GET /tau/v1/usage` for the whole export. To measure a workload, use the
scope's returned URL on the same socket. Keep the scope prefix if you copy a
profile. Scopes attribute usage cooperatively; they do not grant access. The
proxy returns 404 for an unknown scope. Start with an idle scope and wait for
the workload to settle before reading usage.

```sh
api=http://localhost/tau/v1
scope=$(curl -fsS --unix-socket "$sock" -X POST "$api/scopes")
id=$(printf '%s' "$scope" | jq -r .id)
base_url=$(printf '%s' "$scope" | jq -r .base_url)
usage="$api/scopes/$id/usage"
snap=$(curl -fsS --unix-socket "$sock" -X POST "$usage/snapshot" | jq -r .snapshot)
# Run a client with $sock and $base_url (http://localhost/scopes/<id>/v1).
curl -fsS --unix-socket "$sock" "$usage?since=$snap"
curl -fsS --unix-socket "$sock" "$api/limits"
curl -fsS --unix-socket "$sock" -X DELETE "$api/scopes/$id"
```

Reset your view by taking another snapshot. The same snapshot operations work
at aggregate `/tau/v1/usage`. Each baseline remains readable for an hour,
within the same generation and scope (410 on stale or mismatched IDs). The
provider holds 256 snapshots and 128 scopes per export. Scopes expire after an
hour idle. Busy deletion and capacity errors return 409. Management requests
have empty bodies; timestamps are Unix seconds.

Usage reports `generation`, `sampled_at`, `totals` and per-ID `models`.
Snapshots count events at observation time, so a completion can cross a
baseline. `in_flight` and `baseline_in_flight` are gauges at both boundaries.
Sparse counters include requests, admitted, rejected, upstream_attempts,
completed, canceled and failed. Framing errors precede measurement. Check
`usage_samples` for `input_tokens` and `output_tokens`; `cached_input_tokens`
and `reasoning_tokens` are subsets, with `cached_samples` and `reasoning_samples`.
`estimated_micro_usd` uses configured token prices when the usage breakdown
allows an estimate (`cost_samples`). Divide `latency_ms` and `first_token_ms`
by `latency_samples` and `first_token_samples` respectively. Absent counters
mean no observations; missing usage is unknown, not zero. `/limits` reports
policy, active reservations, remaining requests and tokens per window, and
retry timing for the configured maximum.

### Example: compare two candidate harnesses

For each trial, prepare a fresh configuration, state, cache, and runtime inside
the receiving environment. Create a new scope as above. Copy the public
profile into the trial's config, set its base URL to the scoped URL, and run the
candidate before deleting the scope. Set `$trial` to a fresh, short absolute
path and `$candidate` to the Tau build:

```sh
dir="$trial/config/providers/provider-builtin"
mkdir -p "$dir"
jq --arg url "$base_url" '.base_url = $url' \
  "$TAU_FORWARDED_CONFIG_DIR/providers/provider-builtin/development.json" > "$dir/development.json"
printf 'agents:\n  model: development/model-a\n' > "$trial/config/harness.yaml"
"$candidate" --harness-config-dir "$trial/config" --harness-state-dir "$trial/state" \
  --harness-cache-dir "$trial/cache" --harness-runtime-dir "$trial/run" exec - < task.txt
```

To run the candidate in another VM, make the socket reachable from that VM as
well as copying the JSON.
Keep the upstream model fixed across builds and record the route, mediation,
provider generation, settled scope usage, elapsed time and independent verdict.
Use the candidate's own traces for tool and agent diagnostics. The same steps
work in an evaluation runner because forwarding is independent of the command.
