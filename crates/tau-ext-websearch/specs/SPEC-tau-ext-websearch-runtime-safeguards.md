# SPEC-tau-ext-websearch-runtime-safeguards: Websearch runtime safeguards

## Record justification

Concurrency, scheduling, transport deadlines, response bounds, cancellation,
and replay behavior span the extension loop, provider adapters, protocol
terminals, and deterministic tests, so no single implementation artifact owns
the complete safeguard contract.

Tau gives each admitted composite call a 45-second total deadline. Without a
pin, Tau tries up to three eligible configured providers, one at a time and
once each. An explicit pin must name an eligible provider in the full operation
pool. Tau tries that provider once, without advancing the cursor or falling
back. Before each attempt, Tau divides the time left by the number of attempts
still allowed. Unused time carries forward. Rate limits, transport and provider
failures, rejections, invalid or oversize responses, projection failures, and
text that is empty after trimming trigger failover only in automatic mode.
Local validation errors make no provider attempts.

At most eight tool calls run concurrently; a ninth fails immediately with a busy `ToolError` without waiting, leaving
Configure and Disconnect processing responsive. Disconnect may detach blocked
workers; workers may finish, but the reader never blocks waiting for a permit.

HTTP error bodies other than HTTP 429 are capped at 64 KiB. An HTTP 429 returns
the bounded generic advice `web service rate-limited the request; try again
later.` without reading or projecting the provider body. Successful hosted response
bodies are capped at 1 MiB before decode. Decoded provider text retains its
512 KiB pre-projection cap, and the complete serialized `ToolResponse`
result, including headers and separator, is independently capped at 512 KiB.
Expansion from visible-Unicode escaping counts toward that final
bound. Oversize results fail as a `ToolError`; Tau does not truncate them into
a different success contract. A JSON-RPC error above 512 KiB is replaced by a
compact deterministic diagnostic, and every final sanitized model-visible error
is capped to 512 KiB with a UTF-8-safe suffix. Endpoint redaction occurs before
the final cap.

Configured provider-side character budgets do not replace these bounds and are
never emulated by local success truncation. A Firecrawl response that contains a
raw encoded PDF but omits selected markdown remains an invalid/empty provider
outcome under the existing body, diagnostic, and failover bounds.

Cancellation prevents subsequent attempts. An already issued request through
the blocking transport can continue until its allocated attempt deadline and
may consume quota; its response is discarded when cancellation wins before the
serial protocol loop commits another terminal. Every issued failover attempt
may independently consume quota or incur charges. Multi-request adapters check
cancellation between requests, so a canceled Parallel or You.com initialization
cannot proceed to its quota-bearing tool call.

Exa result count defaults to five and accepts only 1–100. Replay-marked
`ToolStarted` deliveries are ignored: they issue no provider request and publish
no result.

Provider URL and diagnostic safety is
[SPEC-tau-ext-websearch-provider-boundary](SPEC-tau-ext-websearch-provider-boundary.md).
