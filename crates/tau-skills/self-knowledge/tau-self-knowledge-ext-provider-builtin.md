---
name: tau-self-knowledge-ext-provider-builtin
description: Use when configuring or troubleshooting Tau provider-builtin, including built-in model providers, ChatGPT/Codex OAuth, OpenAI-compatible Chat Completions, OpenRouter, provider setup, model publication, or tau provider commands.
advertise: false
---

# Tau provider-builtin extension self-knowledge

Only ChatGPT `gpt-6.3-astra` advertises native audio tool results. See
`tau-self-knowledge-blobs` for supported audio formats, size limits and how to call `read_audio`.

A provider `output_too_large` error concerns the completed response, not the
input context. Tau discards the output, retains known billing and does not
automatically retry. A skipped oversized streaming update alone does not fail
the request.

`provider-builtin` runs `tau-ext-provider-builtin`, is enabled by default, and
publishes configured, locally credential-usable models. Publication does not prove
remote authentication, entitlement, or available quota. See `docs/providers.md`
for profile schemas and route-specific detail.
See `docs/renference.md` for the local Renference engine's compatibility,
optional eval metrics, and why normal Tau use stays on the shared provider path.

## Profiles and setup

A config-owned profile can set `"inherits": "<profile-name>"` to inherit omitted
top-level fields from one other config-owned profile in the same instance. Use
the profile name without `.json`. Overrides replace whole fields; credentials
never inherit. For example, `ren-local.json` can inherit `"ren"` and supply only
`base_url`, `unix_socket`, and an explicit `"credential": {"kind": "none"}`.

```sh
tau provider add
tau provider login <name>
tau provider list
tau provider show <name>
tau provider remove <name>
tau provider rename <old> <new>
```

Use `--extension <instance>` when multiple built-in instances exist.
`tau provider add [KIND]` accepts `chatgpt`, `chatgpt-plan`, `grok`,
`chat-completions`, `responses`, and `openrouter`; omission opens a picker.

| Profile kind | Route |
|---|---|
| `chatgpt` | Private ChatGPT/Codex OAuth Responses; inference is WebSocket-only |
| `chatgpt_plan` (CLI `chatgpt-plan`) | Separate public Sign in with ChatGPT plan-sharing Responses/SSE |
| `grok` | Native Grok subscription OAuth |
| `chat_completions` | OpenAI-compatible HTTP/SSE `/chat/completions`, including local servers |
| `openrouter` | Chat Completions with explicit or discovered models |
| `responses` | Generic public `/responses`, explicit model list and `sse` or `websocket` transport |

Only enable `standalone_tool_outputs: true` on a `responses` profile whose
endpoint accepts named `function_call_output` items without a `call_id`.
Otherwise standalone tool data uses the default enveloped user-message carrier.

Settings contain no credentials; typed credentials live in private Secret state.
Add defaults to mutable XDG state. `--config` targets portable XDG config;
`--config --output -` emits credential-free JSON while storing required
credentials locally. Config/state names must be disjoint. Remove accepts
`--config`/`--state` or infers a unique source. The retired `provider-settings/`
directory is not discovered: move only its JSON, not Secret records.

Restart after settings changes; credential rotation takes effect at the next
prompt boundary. Login replaces credentials without modifying settings, config
symlinks, or creating a state shadow. For renamed instances:
`tau provider --extension <instance> login <name>`.

API-key setup offers masked direct entry, a named secret, or keyless operation
where supported. Existing-name selection requires an available source.
`Enter secret name for deferred binding…` instead saves settings without a
Secret record, allowing deployment before the declaration/value exists.
Restart imports the current bound source; unavailable sources disable the profile.
Declare sources under `extensions.provider-builtin.secrets`; there is no ordinary
`extensions.provider-builtin.config` credential schema.

Explicit keyless profiles use `credential: {"kind":"none"}` and never read/write
Secret records. Lost credentials never silently enable keyless requests.
Invalid filenames/profiles or legacy/inline credential fields reject the entire
startup settings snapshot without migration. Missing/malformed referenced
credentials omit the affected profile's models.

`tau dev preview-declarations` inspects config-owned metadata without credentials
or provider runtime work. State-owned profiles are omitted and availability
unverified, so provider results are partial and the command exits nonzero. It is
not effective `print-tools`/`print-prompt` output.

## ChatGPT/Codex

Private `chatgpt` never falls back to HTTP/SSE or a paid API key. At startup,
Tau uses the first `codemode` rule that matches the resolved `provider/model`
when the policy uses rules. Lite requires exclusive code mode (`codemode: true`
or `mode: exclusive` on the first matching rule) and one of the 11 eligible
model IDs in the private ChatGPT catalog. On a forwarded ChatGPT v1 route,
match the resolved route in the receiving Tau's catalog (for example,
`inner/gpt-5.6-sol`). Each hop must also grant the exact model in `lite_models`.
Tau uses Standard in hybrid or traditional mode, or if the route lacks an
eligible model or required grant. The selection applies across all roles on
the route and persists on retry.

Remove the obsolete `responses_lite_compatibility` field from profiles. Codex
uses raw Python for granted `exec` calls in both code modes.

Set top-level `application_idle_timeout_secs: 900` in the credential-free
ChatGPT provider JSON for a fifteen-minute application-message silence limit.
This is not a `harness.yaml` key. Default: 300 seconds; accepted range:
1–4294967295. Consumed Text messages renew the limit, including metadata;
Ping/Pong does not. It is not a total turn deadline and does not alter prewarm,
setup, or standalone compaction limits. Longer limits delay stall recovery.

Tau reuses account/mode/agent WebSockets and `previous_response_id` where
possible. A stale chain can trigger one full-replay repair before semantic output;
it cannot splice a replay onto partial output. Retryable failures return to the
harness-owned logical retry scheduler.

Codex `partial_answer` is visible answer text, not a final summary. Tau preserves
observed phases in history and across model switches. On compatible replay, Tau
keeps unrecognized phase strings as opaque provider syntax and leaves absent
phases absent.
A phase alone requests no continuation. Explicit `end_turn=false` continues the
same outer turn, with at most 16 additional no-tool samplings; exhaustion retains
text/usage and errors.

Use exact published capabilities, not model-name guesses:

- `chatgpt/gpt-6.1-sol` and `chatgpt/gpt-6.1-terra` are selectable without changing
  the `gpt-6-sol` default. Public coding routes
  need `responses`, not Chat Completions tool traffic; tested entries live at
  `crates/tau-ext-provider-builtin/fixtures/provider-models/gpt-6.1-sol.json` and
  `crates/tau-ext-provider-builtin/fixtures/provider-models/gpt-6.1-terra.json`.
- `:model chatgpt/gpt-6.2-astra` and `:model chatgpt/gpt-6.2-sol` select released
  entries without changing defaults. Both have a 1,050,000-token total context,
  922,000-token input cap, 128,000-token output cap, and low through max effort
  (no none/minimal). They support images; phase remains unaudited. Public coding
  routes require `responses`; tested entries live beside the GPT-6.1 fixtures. Prefix edits may discard retained
  reasoning; append instructions where possible.
- Image tool results require exact-route support and role permission.
  `ARCH-tau-provider-codex` records pinned evidence, not live visual-fidelity tests.
  If the provider confirms a prepared blob is missing, it uses a plain
  unavailable marker in that tool result for the request. Corruption and access
  failures stop the request.

Opaque-compacted history can attempt unchanged replay across private account
aliases only within one built-in provider instance, with the same exact upstream
model and effective Responses mode and matching current frozen profiles.
`:model` preflights compatibility. Remote acceptance is not guaranteed; rejection
preserves history rather than stripping opaque bytes or falling back accounts.

### Hosted search and image generation

Audited Standard routes advertise hosted search. Direct private Lite routes
offer standalone `web_search` in exec. Run a query or open a URL or reference,
optionally with `lineno`, `find` (text), or `click` (link number). Domain
allowlists permit queries only. The selected account receives commands
without transcript history. Tau neither retries automatically nor falls
back to external search. To choose external search, call `web_search_external`
when enabled. Turn off `search.candidates.native` to disable both native
paths, or `standalone` to disable only the Lite path.
`agents.web_tools` selects the implementation, cached by default. Hosted search
runs inside inference, not as a Tau tool; ambiguous retries may repeat paid search.
The UI shows `web_search …` during hosted search and updates the same row on
completion with any recognized action and optional target the provider supplies.
These transient rows do not survive cold restart or count as tool facts.
Hosted search may navigate accessible pages without `web_fetch`;
fetch only when content is missing, stale, unreadable, or needs another extraction.
Neither path guarantees complete or current text.

For local models, configure a separate Tool extension with
`suffix: [component, ext-image-command]` and
`config.command: [/absolute/adapter]`. Enable `generate_image` for the role.
Tau sends the prompt to stdin and appends the output PNG filename to the
configured argv, followed by the input filenames in request order. Tau uses
the command only when the selected provider has no eligible native
implementation. A failed call ends without a retry or backend switch. See
`docs/providers.md` for the runnable adapter.

ChatGPT profiles declare `generate_image` by default; opt out with
`image_generation: false`. Roles must opt in with `enable_tools: [generate_image]`;
an instance `tool_prefix` prefixes the alias. Standard and Lite are supported.
Use `{"prompt":"..."}` (non-whitespace, at most 32 KiB) to generate.
Add `attachments: ["0123456789abcdef01234567", ...]` to edit 1–5 originals in
the supplied order. Omitted or empty attachments still generate. Prefer bare
24-digit lowercase hex keys. The `BlobReference` decoder also accepts plain
`tau-blob:KEY` URIs and Markdown autolinks; brackets are not required.
Paths, URLs, file IDs and previews are not accepted. No masks, batches or
automatic recent-image selection.

Inputs must be valid static PNG, JPEG or WebP, at most 16 MiB each and 24 MiB
total. Separate limits cap data URLs at 32 MiB and JSON at 33 MiB. Tau decodes one
raster at a time, with limits of 8192 pixels per axis and 256 MiB per decode.
Inputs at the raw-byte limit can exceed encoded limits due to padding and prefixes.
Attached original bytes and embedded metadata go to the selected account's
remote image service; check disclosure
intent. Blob reads do not pin or renew retention, so later edits can fail.
For a generation-then-edit workflow, pass the first result's `blob` header
as the next call's single attachment and describe changes to “image 1”.

Generation uses fixed `gpt-image-2` on the selected subscription account, without
entitlement probes, account switching, or API-key fallback. Nonempty attachments
use the sibling JSON edit endpoint, without generation fallback or separate
uploads. Edits follow the upstream source and have deterministic tests, but no
live-account verification. Success returns
`blob`, `size`, and `mime_type` headers for the original PNG, at most 16 MiB.
The `blob` header contains a bare 24-digit lowercase hex key. Pass it directly
to `blob_import` or `view_image`; no inline image or store path is returned. Blobs outlive ephemeral transcripts. Ordinary
background/wait/cancel applies; uncertain/failed generation is not retried.
Cancellation during publication may leave an orphan blob. Network deadline:
five minutes; overall call: seven minutes. Expired credentials require login
before another explicit invocation.

## Public Sign in with ChatGPT

`tau provider add chatgpt-plan` requires persistent `--state` or `--config`,
not `--output -`. It registers a separate account/workspace client using a real
loopback callback and direct plan scope; Codex credentials never migrate.
Choose a catalog model and enter missing context limits explicitly.

Use separate names for accounts/workspaces. `login NAME` reauthorizes the same
registration; `logout NAME` attempts remote session revocation and clears local
tokens while retaining registration, reporting unconfirmed revocation. Disabled
grants retain registration without models; repeat add with the same name to grant
permission and choose models.

Refresh uses a per-credential OS lock and saved-token reload. After an ambiguous
exchange failure, sign in again rather than expecting background retries.
Cross-process coordination does not guarantee crash-safe remote token exchange.

This route supports text/reasoning/local Function tools, full history,
`store:false`, `stream:true`, and developer `additional_tools`. It exposes no
hosted/custom tools, image generation, WebSocket continuation, native compaction,
or paid-key fallback. Local-summary compaction remains available.
Only `response.completed` succeeds; inference failures are terminal, without
automatic replay. Catalog visibility does not establish plan entitlement or rule
out separately enabled credits. Validation is offline/loopback, not live-account.

## Native Grok

`tau provider add grok` uses device OAuth and a setup-time catalog snapshot.
`login NAME` replaces credentials; `logout NAME` deletes only local `grok_oauth`,
without remote revocation. Missing credentials withdraw models. Update settings
and restart for model changes.

Exact audited `grok-4.7` and discovered aliases default to Function tools; other
routes require explicit capabilities. Native tool images require opt-in and lack
live verification. Native compaction replays one encrypted item; OAuth compact
entitlement and live fidelity remain unverified.

An exact 401 can force one refresh; 403 cannot. Failed rotation generations need
login. Refresh coordination is process-local: cross-process exchange/crash can
lose rotating tokens. Grok never falls back to ChatGPT auth, cookies, private
Build headers, or paid API keys. Unknown status/output failures remain terminal;
native failures do not select another paid summary implementation.

Do not initiate login, live inference, or paid traffic without consent. No
free/unlimited, entitlement, extra-usage, or quota-safety promise exists; consult
`docs/providers.md` for client-ID, pricing, and partial-limit caveats.

## Compatible and public API models

For llama.cpp over a filesystem Unix socket, add a separately named
`chat_completions` profile with top-level `unix_socket: "/absolute/path.sock"`
and `base_url: "http://localhost/v1"`. Copy your TCP profile's model and
compatibility settings, leave the original file in place, and restart Tau.
Select the new `<profile>/<model>` to use the socket. The URL must use plain
HTTP without userinfo, a query, or a fragment; it supplies the HTTP authority
and path only. Inference and local summaries use the socket without TCP, proxy,
or redirect fallback. Startup does not probe the socket.

For a local Chat Completions server with long queue/prefill waits, set top-level
`application_idle_timeout_secs: 600` in the `chat_completions` profile JSON.
Default: 300 seconds; accepted range: 1–4294967295. The limit starts at backend
dispatch and includes the wait for response headers.
It applies to inference and local summaries.
Only accepted nonempty assistant text, reasoning, tool names, or arguments renew
it; comments, usage, and metadata do not. The thirty-minute absolute cap,
cancellation polling, and connection limits remain unchanged. Longer limits
delay stall recovery. This is neither a model override nor a `harness.yaml` key.

Configure actual context limits and route capabilities. Generic Chat Completions
accepts `supported_tool_types: []` or `["function"]`; parallel support requires
Function support. OpenRouter discovery independently checks `tools`,
`tool_choice`, and `parallel_tool_calls`; absent/unversioned metadata grants
no capability. Tau does not force `provider.require_parameters`.

`max_input_tokens` narrows admission/compaction below `context_window`.
`max_output_tokens` declares capability and clamps a nonzero profile output policy;
policy zero still omits the wire cap. Profile/model `tags` publish their union.

For `Qwen/Qwen3.8-27B`, use model-local explicit `low`/`medium`/`xhigh`
reasoning bands, `single_initial_system_message: true`, role effort `xhigh`,
Qwen's fixed thinking sampler, `chat_template_kwargs.preserve_thinking: true`,
and `reasoning_replay: both`. Use the server's actual context reservation.
Servers lacking top-level `reasoning_effort` should
publish only `xhigh` with wire policy `omit`. Non-thinking needs a separate profile
with no effort and `chat_template_kwargs.enable_thinking: false`.
Start local serving with `TAU_BUILTIN_PROVIDER_PROMPT_CONCURRENCY=1`.

For Chat Completions, Tau matches `qwen4:35b-a3b` and variants that append a
hyphen and a nonempty suffix with no `/`, such as `qwen4:35b-a3b-mtp`.
If the provider has no effort mapping or uses the standard OpenAI mapping,
Tau sends literal `low` below `0.35`, `high` from `0.35` through `0.8`
inclusive, and `xhigh` above `0.8`. For Glimmer, Tau uses this mapping only
for the exact Renference ID `muse-glimmer-1.5`.
Portable effort `0.5` sends `high` because Qwen4 rejects `medium` and
Renference maps it to `high` for Glimmer.
Custom provider effort mappings and explicit model `compat` objects take
precedence over this default. Tau preserves other inherited controls.
See `docs/renference.md` for a Glimmer profile with streamed usage, parallel
tool calls, and Renference's sampling settings. Set role effort to `0.2` to
send `low`. Confirm the vision sidecar works and verify tool-image replay
before enabling vision. Leave Scheme argument grammars and JSON Schema off
for ordinary Glimmer use.

For ordinary Chat Completions inference, use model `extra_body` for sampling
defaults such as `temperature`, `top_p`, `top_k`, and `presence_penalty`.
Use `effort_overrides` to set optional `extra_body` and a positive
`max_output_tokens` for a resolved native selector such as `low`, `high`, or
`xhigh`. Tau merges request keys in provider, model, then tier order. If Tau sends
no selector, it applies only the provider and model defaults. A tier cap can only
lower the limit set by a nonzero provider cap and the model's output capability.
A provider cap of `0` still omits the wire limit. Set
`compat.max_completion_tokens: true` on the effective route to use that wire key.
Local summaries keep their existing settings.

When a response hits the output limit with only reasoning, Tau can continue once.
The diagnostic shows the reported output-token count or, if no count is
available, the number of retained reasoning bytes.

For a verified vision-capable llama.cpp or Renference Chat route, configure both
`input_modalities: ["text", "image"]` and
`tool_result_modalities: ["text", "image"]` on the model entry. The default is
text-only; Tau does not infer vision from the model name.
For Renference Qwen4 (50d584c4), also set this on the model entry:
`image_limits: {max_images: 16, max_request_bytes: 33554432, max_aspect_ratio: 200}`.
With these limits, Tau considers images newest first across replay and marks
omissions in place. The byte limit covers the full JSON body. See `docs/renference.md`.

Public `responses` requires explicit models. Setup preselects WebSocket only for
the exact official OpenAI base URL, otherwise SSE; runtime neither probes nor
falls back between transports. Omitted transport in older profiles means SSE.
Each attempt replays the full typed transcript, without `previous_response_id`
or `store`. This is not Realtime. The route supports text, completed reasoning,
and Function tools, not hosted/custom tools or image/file inputs. Tau preserves
validated opaque reasoning for replay without displaying it.

`responses.models[].reasoning_effort.mapping` uses increasing cut points/native
levels starting at `0.0`. Omission maps `[none, minimal, low, medium, high, xhigh, max]`;
`[]` disables control. Boundaries at/below `0.5` select the higher band; those
above select the preceding lower band. Migrate retired `efforts` arrays.

Public Responses `response.incomplete_details.reason: "max_output_tokens"`
preserves validated partial output/usage but never retries unchanged requests or
executes truncated Function calls. Replay-safe plain reasoning-only output may
use one bounded continuation. Other incomplete reasons remain failures.

Set `compat.scheme_exec_grammar: true` only after you verify that the direct
Chat Completions route has Renference argument grammars enabled. Tau
constrains Scheme `exec.code` on ordinary inference requests that allow tool
calls. Forwarding omits this setting.

For `tau exec --require-response-schema`, enable native JSON Schema decoding
only on direct Chat Completions endpoints known to accept
`response_format.type = json_schema`. Set `json_schema: true` in the effective
`compat` object. If the model defines `compat`, that object replaces the
provider's `compat`, so set the field on the model. Use a tool-free role and a
simple schema you trust. With forwarding, unsupported
keywords, tools, or status trailers, `tau exec` validates the answer locally
without native decoding. See `docs/renference.md#structured-answers` for a
working configuration.

## Retries and compaction

ChatGPT/Codex, Chat Completions, and OpenRouter inference retries until success or
cancellation unless Tau proves the unchanged request invalid. Unknown failures
retry conservatively; billing/quota/auth/configuration failures retry slowly.
This does not apply to the terminal-failure policies above.

Retry delays release worker slots. Override the default concurrency of 16 with
`TAU_BUILTIN_PROVIDER_PROMPT_CONCURRENCY`. The harness owns delays and cooldowns
scoped to the exact provider connection and profile epoch. Content-free
credential preparation and a worker-slot grant precede each new prompt.
Every successor has a fresh ID in the same episode and turn; ordinary inference
rebuilds current committed context rather than replaying a parked full request.
Server timing hints remain lower bounds except usage-window reset estimates:
Tau keeps bounded probes because access may return early. Committed ordinary
retry debt survives cold restart, but process-local grants, cooldown identities
and private credential anchors do not. Use `:retry` to claim the selected
obligation once before fresh credential preparation, or cancel to stop.
A successful exact-generation manual probe can wake same-profile peers;
refreshing the quota display does not clear cooldowns. Every failed attempt retains
only its own available usage and diagnostic response ID. Missing accounting
stays unknown and never inherits from an earlier attempt.

An exact high-volume streaming loop stops with `stop_reason: repetition_detected`
and clears tentative output. The harness treats it as a loop guard, not a
retryable provider turn.

Rejected OAuth refresh generations remain suppressed within the process until
credentials/profile change. An exact provider 401 permits one forced refresh,
not replay with the rejected bearer if recovery fails. A failed preemptive refresh
can use only the authoritative still-valid access token.

`compact`/`agent_compact` require advertised standalone capability.
In Standard and Lite, Tau tries native standalone compaction first for every
private Codex model. Set `"native_compaction": false` in a `chatgpt` or
`forwarded_chatgpt` profile to skip the native attempt and use local summary.
This setting also disables inline context management during ordinary inference
and removes the provider-default threshold (90% of the raw window, capped at
the input limit).
Known native absence uses local summary; a definitive native rejection before
semantic output permits one local request in the same transaction.
Cancellation/post-content failure never falls back. Configured thresholds remain
independent of native support; `provider_default` without a numeric default
has no boundary.

Standalone pre-output transport failures remain pending in five-attempt bursts,
with one-, two-, four-, then capped five-minute backoffs between bursts.
Other transient failures stop at or beyond the fifth total attempt.
Terminal failures pause inference until explicit `:compact` or authorized
`agent_compact`; ingress/timers do not rearm them. Restart pauses interrupted
compaction. Clean empty/reasoning-only local summaries may retreat to a smaller
complete prefix, at most four successors; exhaustion needs explicit recovery.

Codex locally rejects actual outgoing WebSocket envelopes above 16,000,000 bytes.
It checks the chosen delta or full request, not a hypothetical full replay.
Local size rejection and peer 1009 do not authorize retrying identical work.
Without semantic output, the harness can use smaller-prefix compaction. The CLI
shows one concise warning per retreat chain. Successful compaction resumes
ordinary inference with the exact suffix. Fresh capacity need can compact again
unless the previous accepted replacement grew in ordinary-input encoded bytes. Equality is not growth, and
byte counts never supply token usage or establish token thresholds.

Chat Completions/OpenRouter/public Responses advertise local-summary compaction
when context is nonzero. `local_summary_compaction` accepts optional
`max_output_tokens` and `max_output_bytes`; `{}` keeps defaults:
inherited ordinary output policy, 256 KiB output-byte bound,
no proactive threshold. No separate default generation cap exists. Retired
`max_input_bytes`, `serialization_profile`, and `context_window_tokens` keys
are invalid.

Summary requests retain the ordinary prefix and append a harness instruction.
Any returned tool call fails without execution. Tau accepts nonempty bounded
final text, discards reasoning, and stores one synthetic checkpoint.
Chat Completions output-limit continuations assemble the narrative; warnings
require checking both Tau policy and server generation caps. Cancellation,
post-output failure, insufficient context, or route loss does not authorize
ambiguous resend. Native compaction counts `N/?` describe observed activity,
not percentage reduction; only canonical success seals `N/N`.

## Cache, cost, and diagnostics

Chat Completions ignores cache counters unless `compat.cache_usage` selects
`open_ai` or `deep_seek`; pair this with `compat.stream_options: true`.
OpenRouter selects streamed read/write telemetry but publishes no cache contract:
upstream residency, privacy, and lifecycle remain unknown.

Generic Chat Completions/public Responses `cache_contract` is an operator
assertion about the exact route, not discovery. Hits do not prove TTL.
Tau has no native Anthropic/Gemini cache-object create/PATCH/delete client.
Cache refresh is disabled by default; global opt-in still requires safe sliding
read-renewal contracts, explicit prices/quota policy, and measured break-even
evidence. It does not authorize unbounded idle traffic.

Route-local OpenAI cache controls:

- `compat.openai_prompt_cache.key: agent` derives a stable key.
- Both adapters accept `options: { mode: implicit, ttl: 30m }`.
- Chat Completions explicit mode:
  `options: { mode: explicit, ttl: 30m, boundary: system_prompt }`.
- Public Responses explicit mode:
  `options: { mode: explicit, ttl: 30m, boundary: first_input_text }`.
  This marks the first eligible non-assistant text block. On OpenAI's public
  GPT-6.2 Astra and Sol routes, the reusable prefix of Tau's built-in prompt
  supplies that block in an initial developer message when the renderer identifies
  the prefix. This is not a cross-agent cache. If no eligible block exists, the
  request fails locally.

Implicit mode may write volatile suffixes at a premium. Retired
`compat.prompt_cache_key: bool` and `retention: in_memory` / `"24h"` settings are
invalid; Tau does not translate them to the new contract.

Optional prices are nonnegative decimal USD values:
`est_uncached_input_cost_1m_usd`, `est_cached_input_cost_1m_usd`,
`est_cache_write_input_cost_1m_usd`, `est_output_cost_1m_usd`, and
`est_cache_storage_cost_1m_token_hour_usd`. Quote fractional decimals; integers
are accepted. Missing prices can use fallback estimates even for local/free
models. Displays are rough current-runtime API equivalents, not subscription
billing; see `docs/provider-price-audit.md`.

ChatGPT quota `Q?` means weekly data is unavailable, stale, or unbound.
`Q-`, `Q=`, `Q+`, `Q!` require fresh exact-model pool binding; credits do not
count as weekly usage.

`cache_diagnostics: off|metadata` freezes at startup. Metadata and separate exact
request/response captures default on for durable inference/compaction; disabling
metadata does not disable exact captures. Ephemeral activity is excluded.
Inspect native compact `received_response`/`raw_events` and terminal/truncation
flags, not the synthetic finished capture. `tau agent/session cache` recognizes
scalar records but does not analyze them; see `docs/agent-cache.md`.

## Networking

Startup snapshots `http_proxy`, `https_proxy`, `all_proxy`, `no_proxy`; lowercase
wins over uppercase. HTTP/WS use the HTTP class, HTTPS/WSS the HTTPS class, then
`ALL_PROXY`. Only `NO_PROXY` bypasses a selected proxy; failures never fall back
directly. Supported proxies use HTTP/HTTPS with optional percent-encoded Basic
credentials, not SOCKS, PAC/WPAD, desktop discovery, or integrated auth.
Redirects are unsupported. Restart after environment changes.

TLS uses platform trust. `TAU_PROVIDER_CA_BUNDLE` adds a bounded certificate-only
PEM bundle at startup; it cannot disable/replace verification. Hidden HTTPS/WSS
CONNECT 407s may appear as redacted proxy-route transport failures.

## Forwarded inference

When the shell attaches a `chatgpt` v1 service, it generates a `forwarded_chatgpt`
profile that uses standard Codex Responses over the supplied Unix socket. The
client keeps native pooling, compaction, prewarm, and retries without account
setup, quota probes, or hosted tools. Use a publisher that serves `chatgpt` v1;
the Chat Completions route below serves a different protocol. Both clients
support scoped base URLs.

Enable named services with `extensions.provider-builtin.config.forward`. See
`docs/providers.md` for the YAML example and HTTP contract. Use exact
`profile/model` IDs from one Chat Completions route. With `protocol: chatgpt`,
use one standard ChatGPT OAuth profile or one `forwarded_chatgpt` profile.
Omit token caps for ChatGPT, set `max_request_bytes` up to 16000000 and use
normal service tier. To re-export a model from `bench`, list
`bench/gpt-5.6-sol` in the receiving Tau's `forward.inner`, enable
`provider-builtin/inner` in its shell and select `inner/gpt-5.6-sol` in the
next Tau. Only the root needs OAuth. Run tools in the receiving Tau.
Each hop must pass along the Lite grant for the exact model it re-exports,
regardless of its own code mode. Only a receiving Tau in exclusive code mode
can select Lite. In the next Tau, match `inner/gpt-5.6-sol` in the `codemode`
rules. The upstream ID `bench/gpt-5.6-sol` is for the export configuration.
Each hop checks every create against its own rolling request and concurrency
limits. Processes that can reach a projected socket share the export's
rolling limits, and retries can spend the allowance again.

Other software, including evaluation clients, can use the exported
provider's protocol on the same socket. On a ChatGPT WebSocket upgrade, you
can send `thread-id` or `session-id`, or omit both. The relay forwards
accepted `response.create` text unchanged and requires no Tau-specific
metadata or cache-key conventions. At each hop the export checks the model
grant, Lite entitlement, normal service tier, local tool declarations, and
export limits.

Add `responses: true` to a compatible `chat_completions` export to serve
`POST /scopes/<id>/v1/responses` on the same socket. Both APIs share one meter
and model list. Send the full text history with `stream: true` and use local
functions. Look for `response.completed` with status `completed`. For nested
Codex, see the temporary loopback transport example in `docs/renference.md`.

Set `limits.scope: provider_generation` to acknowledge that a publisher or
harness restart resets enforcement and measurement.

Set `extensions.core-shell.config.forwarded_providers` to
`[provider-builtin/development]` to expose `development`.
Once the export attaches, run this in a receiving command:
`sock=$(jq -er '.development.unix_socket' "$TAU_FORWARDED_CONFIG_DIR/endpoints.json")`.
Use `$sock` for `GET /v1/models` and
streaming `POST /v1/chat/completions` with no API key. Use a fresh cooperative
scope per workload. Configure the client with the returned base URL, including
the scope prefix. Take a snapshot to start a new measurement phase; this
changes your baseline without resetting limits. Read usage after the workload
settles. Compare generations and check `in_flight` and `usage_samples`.
Missing token usage is unknown. Omit `/scopes/$id` from the usage path for
aggregate totals.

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
