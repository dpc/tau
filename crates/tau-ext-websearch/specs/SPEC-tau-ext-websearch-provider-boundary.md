# SPEC-tau-ext-websearch-provider-boundary: Hosted provider boundary

## Record justification

The provider boundary spans adapter-specific tool schemas, endpoint
configuration, MCP/REST transport, result projection, and diagnostic sanitization, so
no single implementation area can own the complete external-content contract.

Provider calls send model-supplied tool arguments to external hosted MCP or
REST services. Provider output is untrusted web content that can contain prompt
injection, misleading text, or large payloads before it re-enters model context.
For prompt-correlated calls, the harness may attach a model-hidden
`allowed_web_domains` invocation policy to `tool.started`. The extension never
accepts this authority from model-visible arguments or `tool.request`.

Fetch validates and normalizes the requested absolute HTTP(S) target before
permit acquisition, provider selection, or extractor contact. It rejects
userinfo, IP literals, and hosts outside the exact-or-subdomain allowlist. This
is a requested-target gate, not a network sandbox: an extractor can follow
redirects or load subresources outside the allowlist.

Restricted search is eligible only for adapters whose declaration promises
provider-side per-call filtering. Filtering returned results is not an egress
control. A model can use `provider` to narrow adapter selection within the harness
policy, which the runtime enforces. If no configured adapter declares enforcement, the
logical search candidate is unavailable and makes no network requests.
Configured excluded domains are soft provider preferences, not authority. When
an adapter cannot combine them with a harness-authored allowlist, it omits the
exclusions and sends the allowlist unchanged; it never subtracts sets, rewrites
the query, or post-filters results as an egress control.
Each Parallel and You.com attempt performs the MCP initialize/initialized
handshake before `tools/call`, sends the negotiated protocol header only after
initialization, requires the server's tools capability, and returns any
server-issued session id on subsequent requests. All handshake requests share
the scheduler-owned attempt deadline and, when configured, the same bearer
credential.

Every successful result uses the shared `ToolResponse` serializer under
[SPEC-context-output-formatting](../../tau-harness/specs/SPEC-context-output-formatting.md#canonical-tool-text),
not an XML-like wrapper. The extension supplies the `adapter` and `operation`
headers in both direct results and nested codemode text. The `adapter` names
the adapter that returned the result, including after failover.
Exa, Parallel, Tavily, and Firecrawl support search and fetch. You.com and
Brave support search only. The headers list `adapter` first and `operation`
second. They do not repeat the query, requested URL, tool-call id, endpoint,
MCP id, remote tool name, or extension identifier.
Provider-returned titles, URLs, sources, ranks, and similar metadata remain
untrusted claims in the body.

The adapter is the locally selected adaptation path, not authentication of page
authorship, truth, freshness, or provider-returned metadata. There is no sender
authentication analogue. Controls other than ASCII LF, bidi and zero-width/default-ignorable
structure, variation selectors, fillers, and noncharacters become visible
Unicode escapes. LF remains a real line break, distinct from literal backslash-u text.
All other body text remains literal, including markup, ampersands, quotes, and
entity-like text. Remote apparent headers remain body data after the canonical
separator; remote content cannot author trusted headers. This is
defense-in-depth rather than a sandbox: body prose remains capable of prompt
injection and grants no identity, routing, instruction, tool, authorization, or
egress authority. See
[SPEC-context-output-formatting](../../tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes)
for the distinct injected-user carrier. Historical stored web wrappers remain
unchanged; recognition does not authorize new emission.

Endpoint URLs are validated when configuration is applied. Production endpoints
must use HTTPS; plaintext HTTP is accepted only for loopback test endpoints.
Userinfo credentials and unsupported schemes are rejected. Provider requests do
not follow HTTP redirects because a redirect target has not passed this endpoint
validation and could cross the configured scheme, origin, and redaction
boundary. A provider that redirects must be configured using its final URL.

Raw endpoint URLs are log-sensitive because userinfo, query strings, or
fragments can contain secrets, so logs do not print them. Provider transport
diagnostics and JSON-RPC error messages can become model-visible tool errors.
Before return, endpoint-derived secrets are sanitized and the diagnostic is
bounded.

Credentialed adapters resolve API keys from named Tau secrets rather than
ordinary extension configuration. Provider requests carry credentials only in
the documented authentication header. Model-visible and logged diagnostics
redact both endpoint material and credential values.
Only harness-declared optional absence permits a configured missing reference
to use an existing anonymous adapter or omit a credential-required adapter.
Missing metadata remains strict; authentication rejection never removes a
supplied key or retries that adapter anonymously. The harness retains source
resolution authority under
[SPEC-extension-secret-storage](../../../specs/SPEC-extension-secret-storage.md).

Provider-side content budgets and cache ages remain request hints. Unsupported
controls are omitted rather than emulated locally. Firecrawl PDF parsing
disabled sends an empty parser list, but the adapter still selects only markdown
and never projects a returned encoded file.

Response and diagnostic bounds are specified by
[SPEC-tau-ext-websearch-runtime-safeguards](SPEC-tau-ext-websearch-runtime-safeguards.md).
Provider defaults, configuration aliases, and tool shape are described by
[the component README](../README.md) and
[ARCH-tau-ext-websearch](ARCH-tau-ext-websearch.md).

Composite calls return only the first non-empty successful provider projection;
they do not merge, rank, or deduplicate provider bodies. All-provider errors
contain only ordered stable adapter/category pairs and are bounded to 1 KiB.
Compact attempt display uses only closed adapter names and markers, never raw
errors, endpoints, credentials, queries, or requested URLs.
