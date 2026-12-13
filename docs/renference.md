# Renference in Tau

Renference is a local inference engine built for Qwen4-35B-A3B on the AMD
Radeon AI PRO R9700. The server features below describe Renference revision
`69520112`.

## Why Tau uses the shared provider path

For normal use, configure Renference with `tau provider add chat-completions`.
Point `base_url` at the server's listening TCP address with `/v1` (for example,
`http://127.0.0.1:18012/v1`), and set Tau's model ID and `context_window` to
match the server. Local requests
have no per-request charge and negligible transport latency. We use the shared
path so local runs exercise the same request, usage, and context handling as
other backends, without relying on a local-only fast path.

Tau does not call Renference's tokenizer before each turn or use it to decide
when to compact. Use token counts and model metadata to investigate a
suspected mismatch with the configured context window.

## Server features and Tau compatibility

| Renference offers | What Tau can use |
| --- | --- |
| Chat Completions and a model catalog, including `context_length` and advertised capabilities | Regular Chat Completions works through Tau's shared provider. The capability flags are hard-coded server metadata, not a negotiation of what a particular request supports. |
| `POST /v1/tokenize` counts raw text or the rendered Chat prompt (including image tokens), and reports `max_context`; `POST /v1/messages/count_tokens` handles the Anthropic shape | Useful for explicit diagnostics. Neither endpoint is part of the normal Tau provider path or exposed by Chat Completions forwarding. |
| OpenAI Responses and Anthropic Messages APIs | Renference Responses takes full input history rather than supporting `previous_response_id`. Tau's generic Responses provider connects directly over HTTP/SSE; it has no Unix-socket transport. Chat Completions forwarding exposes `/v1/models` and `/v1/chat/completions`, not Responses or Messages. |
| Inline multi-image user input, up to 16 images in a 32 MiB request | User images are not native tool-result images. Renference accepts images only in user messages at this revision, and Tau's Chat Completions forwarding accepts text only. |
| Constrained JSON/JSON Schema with Chat `response_format` or Responses `text.format` | It applies to tool-free final output after thinking; `oneOf` is treated like `anyOf`. Normal Tau use does not depend on it, and Chat Completions forwarding does not pass `response_format`. |

Responses forwarding and native tool-result images are separate integration
work; server support for Responses or user images does not supply either.

## Optional evaluation metrics

Renference exposes Prometheus metrics at `GET /metrics` and runtime and cache
counters at `GET /v1/status`. An eval runner can query the engine directly to
investigate throughput or cache behavior in a controlled run. The metrics
reflect aggregate activity or the latest observation, so concurrent traffic
can make attribution ambiguous. Prefer per-request Chat Completions `usage` for
request-level accounting and Tau's
[private cache diagnostics](agent-cache.md) for nearest-prefix details.
Treat these engine-specific endpoints as optional instrumentation: portable
evals and normal agent runs must work without them.
