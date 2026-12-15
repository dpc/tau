# Renference in Tau

Renference is a local inference engine built for Qwen4-35B-A3B on the AMD
Radeon AI PRO R9700. This guide covers server features at Renference revision
`69520112`, except for vision, verified at `50d584c4`.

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
| OpenAI Responses and Anthropic Messages APIs | Send the full input history to Renference Responses; it does not support `previous_response_id`. Tau's generic Responses provider connects directly over HTTP/SSE and has no Unix-socket transport. To use the Unix socket of a compatible Chat Completions export, enable scoped Responses on that export. |
| Inline multi-image user and tool messages | Configure [native tool images](#native-tool-images) on a verified direct Chat route. Chat Completions forwarding remains text-only. |
| Constrained JSON/JSON Schema with Chat `response_format` or Responses `text.format` | It applies to tool-free final output after thinking; `oneOf` is treated like `anyOf`. Normal Tau use does not depend on it, and Chat Completions forwarding does not pass `response_format`. |

## Native tool images

For a verified Renference Qwen4 endpoint and projector, add these settings to
the matching direct Chat Completions model entry in `models[]`. Use the upstream
model ID. The tested catalog advertises `vision` and `tool_images` but gives no
numeric limits. Tau does not infer limits or enable images from the model name.

```json
{
  "id": "qwen4-35b-iq6",
  "context_window": 262144,
  "input_modalities": ["text", "image"],
  "tool_result_modalities": ["text", "image"],
  "image_limits": {
    "max_images": 16,
    "max_request_bytes": 33554432,
    "max_aspect_ratio": 200
  }
}
```

Renference accepts PNG, JPEG and WebP. It treats `detail: "high"` as
`auto`, composites alpha onto white and uses at most 512 prompt rows per
image. Its 16-image and 32 MiB JSON limits cover the entire request,
including replayed history. Tau [selects images newest first](providers.md#chat-image-limits)
and skips images whose long side is more than 200 times their short side.
The context window is separate.

## Experimental Scheme grammar

On a direct Chat Completions endpoint that supports request-supplied Lark
grammars, enable the server feature. Set `"scheme_exec_grammar": true` in the
profile's `compat` object, or in the model's `compat` object if the model
defines one. Select [Scheme code mode](codemode.md) for the model and grant
`exec`. Use matching harness and provider builds (protocol 29.54 or later).
The setting defaults to off. Leave it off for an unconstrained baseline.

Tau sends `tool_argument_grammars` only on ordinary inference requests that
allow calls to the harness's Scheme Function `exec`. The grammar targets the
tool's visible name and constrains only its `code` string. Pass `vm_id` and
`wait_seconds` separately.

The [generation subset](../crates/tau-provider-chat-completions/src/scheme.lark)
balances parentheses, requires whitespace between forms and omits comments.
These constraints don't guarantee valid values, successful evaluation or
completion before truncation. A server may reject or ignore an unsupported
request. Verify that the server enforces the grammar before comparing runs.
Tau does not retry without the grammar.

## Structured answers

To constrain generation for `tau exec` answers, set `"json_schema": true` in
the direct Chat Completions profile's effective `compat` object. If the model
has its own `compat`, add the field there and keep the model's existing
settings. Save this example as `providers/provider-builtin/local.json` in the
Tau configuration directory and use your server's model ID and address:

```json
{
  "kind": "chat_completions",
  "base_url": "http://127.0.0.1:18012/v1",
  "credential": {"kind": "none"},
  "models": [{"id": "classifier"}],
  "compat": {"json_schema": true}
}
```

Choose a tool-free role in `harness.yaml`:

```yaml
agents:
  role_groups:
    scripts:
      enable: true
      roles:
        classify:
          model: local/classifier
          tools: []
```

```sh
echo '{"enum":["positive","negative"]}' > sentiment.json
tau exec --nested=inherit -r classify --require-response-schema sentiment.json 'Classify this review: I loved the film.'
```

Tau sends `response_format.type = json_schema` on the first ordinary inference
of the task and each correction if that inference is eligible. Otherwise Tau
omits the hint for that turn. This does not add a generation pass. Use only
trusted schema files because Renference can include the schema as a system
instruction.

Inherited tool enables can add tools even with `tools: []`. Tau checks the
effective tool set to determine eligibility. For tool-enabled roles, Tau uses only
[local validation](cli-exec.md#require-a-json-answer) because the grammar could
block tool calls. See [Chat compatibility](providers.md#chat-completions-compatibility)
for other exclusions and the supported schema subset.

## Nested Codex

Enable [scoped Responses](providers.md#forwarding-scoped-responses) on your
Renference export. Use a model with `compat.parallel_tool_calls: true` and
`compat.tool_choice: true`. Parallel calls also require the model's
`supports_parallel_tool_calls: true` (the default). The server needs the
upstream fix `fix(serve): bracket Responses deltas with ordered output items`
to emit assistant `response.output_item.added` and `response.output_item.done`
around the text deltas. Older builds that send deltas alone can leave Codex
stdout empty.
Tau forwards the events the server sends and does not add missing item events.

Codex CLI 0.174.0 expects a URL. This Bash example uses nginx for transport
only. A temporary loopback listener checks a fresh random bearer token and
forwards POST requests to one scoped endpoint without passing on the local
credentials. After `development` attaches, run the example in an isolated
receiving shell with nginx, OpenSSL, curl, jq and Codex installed. Use a free
port and keep loopback traffic out of proxies. Replace `model-a` with the wire
ID listed by the export.

```bash
set -eu
sock=$(jq -er '.development.unix_socket' "$TAU_FORWARDED_CONFIG_DIR/endpoints.json")
id=$(curl -fsS --unix-socket "$sock" -X POST http://localhost/tau/v1/scopes | jq -er .id)
model=model-a
d=$(mktemp -d)
REN_TOKEN=$(openssl rand -hex 32)
test -n "$REN_TOKEN"
export REN_TOKEN
export CODEX_HOME="$d/codex"
mkdir "$CODEX_HOME"
cat >"$d/nginx.conf" <<EOF
daemon off;
master_process off;
pid $d/pid;
error_log stderr;
events {}
http {
  access_log off;
  server {
    listen 127.0.0.1:18172;
    location = /v1/responses {
      if (\$request_method != POST) { return 405; }
      if (\$http_authorization != "Bearer $REN_TOKEN") { return 403; }
      client_max_body_size 4m;
      client_body_buffer_size 4m;
      proxy_pass_request_headers off;
      proxy_http_version 1.1;
      proxy_buffering off;
      proxy_read_timeout 600s;
      proxy_pass http://unix:$sock:/scopes/$id/v1/responses;
    }
    location / { return 404; }
  }
}
EOF
nginx -p "$d/" -c nginx.conf -e stderr &
pid=$!
trap 'kill "$pid" || :; wait "$pid" || :; rm -rf "$d"' EXIT
until test -s "$d/pid"; do kill -0 "$pid"; sleep .05; done
test "$(cat "$d/pid")" = "$pid"
codex exec --ephemeral --skip-git-repo-check -m "$model" --disable multi_agent \
  -c 'web_search="disabled"' -c 'model_provider="ren"' \
  -c 'model_providers.ren={name="Ren",base_url="http://127.0.0.1:18172/v1",env_key="REN_TOKEN",wire_api="responses",request_max_retries=0,stream_max_retries=0}' 'Hello'
curl -fsS --unix-socket "$sock" "http://localhost/tau/v1/scopes/$id/usage"
```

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
