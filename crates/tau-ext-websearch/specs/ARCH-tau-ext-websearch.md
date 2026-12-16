# ARCH-tau-ext-websearch: tau-ext-websearch architecture

`std-websearch` runs the `tau-ext-websearch` process and is enabled by default.
The extension adapts hosted MCP and REST web providers into Tau tools. Default
model-visible `web_search` and `web_fetch` tools rotate independently through
ordered provider pools and perform bounded sequential failover. Search defaults
to Exa, Parallel, and anonymous You.com; fetch defaults to Exa and Parallel.
Exa and Parallel may optionally authenticate without changing pool membership,
and You.com may switch from its anonymous free profile to its authenticated MCP
endpoint. Credentialed Brave search and Tavily/Firecrawl search/fetch adapters
may be added explicitly. Provider-specific Exa and Parallel tools remain
disabled by default for explicit role opt-in. An ordered list with one provider
gives the default tool explicit single-provider behavior.

Optional provider-neutral request preferences cover PDF parsing and page caps,
recency, soft excluded domains, locale, search depth, provider-side content
budgets, and cache age. Omitted preferences preserve existing provider requests.
Each adapter applies only supported controls; the component README owns the
current support matrix and operational cost caveats.

The extension process keeps an in-memory cursor for each operation and
advances it once per admitted composite call that omits `provider`. Provider
pins, argument validation, busy rejection, and replay leave it unchanged.
The schema and codemode catalog list choices from the configured operation
pool after the extension removes providers that lack required credentials.
The serial protocol loop reserves starts before workers launch, so concurrent
completion cannot change order.

Every successful provider path serializes typed external web content under the
shared `ToolResponse` header/payload contract in
[SPEC-context-output-formatting](../../tau-harness/specs/SPEC-context-output-formatting.md#canonical-tool-text),
then submits explicit CBOR `ToolOutput` in an invocation-correlated
`tool.result_reported`. Shared projection produces the text, and the harness
publishes the canonical terminal/provider projections. Transcript, replay,
compaction, Chat Completions, and Codex/Responses paths retain their normal
semantics without a websearch-specific protocol or persistence representation.
Provider workers transfer their sole terminal outcome to the protocol loop over
an unbounded internal channel. The loop performs checked ordered publication and
retains the in-flight permit until that write succeeds; output failure exits the
extension so harness disconnect cleanup can settle the routed call. Optional
display progress remains detached. Complete ordered attempt history uses
generic `ToolUseState` metadata on progress and terminal events. Cancellation
terminals retain it through optional `ToolCancelled.display`.

Provider trust, endpoint, transport, and redaction behavior is
[SPEC-tau-ext-websearch-provider-boundary](SPEC-tau-ext-websearch-provider-boundary.md).
Concurrency and independent resource caps are
[SPEC-tau-ext-websearch-runtime-safeguards](SPEC-tau-ext-websearch-runtime-safeguards.md).
