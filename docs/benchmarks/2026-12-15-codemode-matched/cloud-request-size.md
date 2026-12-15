# Cloud code mode: first-request size by tool grant

[Matched benchmark](README.md) · [Live trial rows](trials.csv) · [Methods](methods.md)

Traditional mode includes the full JSON tool declarations in its request.
On the narrow benchmark grant, exclusive mode saved **1,387 bytes** in tool
objects but added **6,448 bytes** of raw developer text, mostly general
instructions for using Python. With JSON escaping and request wrapper changes,
the first request was **5,295 bytes** larger. With the broader built-in engineer
grant, exclusive mode replaces larger tool declarations and the first request
was **5,844 bytes** smaller. Both comparisons measure serialized request
bytes; provider token counts and billing are separate.

## Offline replay

The replay used the hash-verified Tau binary and Python worker from
\`969059a67e13c2fc5005380ec51a213e2f706fce\` (see [SHA-256 manifest](SHA256SUMS)),
an isolated \`lookup\` task, medium effort, and a keyless local WebSocket stub.
We captured one initial \`response.create\` per mode per cloud model without
calling a provider or running inference. We measured compact UTF-8 JSON with
literal Unicode after reserialization, excluding WebSocket framing. We counted
raw developer text before JSON escaping.

## Original benchmark grant

Terra 6.1, Sol 6.2, and Astra 6.3 had the same **+5,295 byte** whole-request
difference.

| Initial request | Traditional bytes | Exclusive bytes | Difference |
| --- | ---: | ---: | ---: |
| Main developer text, raw | 2,532 | 8,980 | +6,448 |
| Main developer message JSON (includes the text above) | 2,657 | 9,204 | +6,547 |
| Tool objects, JSON sum | 4,437 | 3,050 | −1,387 |
| Remaining JSON including wrappers, Terra and Astra | 995 | 1,130 | +135 |
| Whole request, Terra and Astra | 8,089 | 13,384 | +5,295 |
| Whole request, Sol | 8,085 | 13,380 | +5,295 |

Traditional declares \`apply_patch\` (844 bytes), \`shell_command\` (1,329), and
\`wait\` (2,264). Exclusive declares \`exec\` (786) and the same \`wait\`. The
change from Standard to Lite request framing also moves tool objects into
\`additional_tools\` and sets \`parallel_tool_calls\` to false; Python can still
run nested tool calls concurrently.

### Developer text

The shared text is 2,427 bytes. The route-specific parallelism paragraph is
105 bytes in traditional and 125 in exclusive. The additional \`exec\` block
is 6,428 bytes, of which 550 are the two tool signatures. Section counts include
whitespace up to the next heading or opening line. To see the measured
templates, read these paths at revision `969059a6`:
[\`prompt.md\`](../../../crates/tau-harness/src/codemode/prompt.md) and
[\`system-prefix.hbs\`](../../../crates/tau-harness/prompts/system-prefix.hbs).

| Exclusive-only section | Bytes |
| --- | ---: |
| Heading, invocation, and outer wait | 250 |
| Restricted Python and async call API | 720 |
| Concurrency and pipelining | 674 |
| Display limits | 175 |
| \`print_user\` | 364 |
| \`finish\` | 741 |
| VM persistence and futures | 505 |
| Progress updates | 449 |
| Monitor and notification semantics | 783 |
| Shell result guidance | 319 |
| Single command example | 207 |
| Concurrent command example | 404 |
| Catalog heading, legend, fences, and whitespace | 287 |
| Two signatures, including their internal newline | 550 |

## Tool-grant sweep

We reused the offline setup and task with Astra 6.3. For each grant, we measured
the requests Tau emitted in both modes. The traditional tool count covers its
native declarations. Difference is exclusive minus traditional.

| Grant | Traditional tools | Traditional bytes | Exclusive bytes | Difference |
| --- | ---: | ---: | ---: | ---: |
| Original benchmark | 3 | 8,089 | 13,384 | +5,295 |
| Intermediate | 11 | 13,516 | 14,720 | +1,204 |
| Intermediate + message | 12 | 15,039 | 15,085 | +46 |
| Intermediate + timer | 12 | 15,571 | 14,973 | −598 |
| Intermediate + message and timer | 13 | 17,094 | 15,338 | −1,756 |
| Above + agent_start and agent_watch | 15 | 18,435 | 15,598 | −2,837 |
| Built-in engineer | 24 | 24,515 | 18,671 | −5,844 |
| Coordinator-like built-in subset | 27 | 26,330 | 19,338 | −6,992 |

- **Intermediate** adds \`workdir\`, \`cancel\`, \`skill\`, \`web_search\`, \`web_fetch\`,
  \`self_info\`, \`export\`, and \`import\` to the benchmark grant. These are synthetic
  grants on the built-in engineer role. The two 12-tool rows have opposite
  outcomes: descriptions, schemas, Python signatures, and conditional prompt
  sections change with the tool mix.
- **Built-in engineer** uses \`tau exec --role engineer\` with the benchmark
  allowlist and delegation restriction removed. Tool objects fall from
  17,882 to 3,214 bytes; raw developer text rises from 5,234 to 13,838 bytes,
  including 3,808 bytes of Python signatures. Exclusive declares \`compact\`,
  \`exec\`, and \`wait\`, and exposes 21 signatures. Media and status use
  different surfaces between modes; this compares production policies, not
  a mechanical schema substitution.
- **Coordinator-like subset** adds \`shutdown\`, \`session_list\`, and \`dir_lock\`
  to the built-in engineer. Tool objects fall from 19,694 to 3,501 bytes;
  developer text rises from 5,234 to 14,215 bytes. Exclusive has four native
  declarations and 23 signatures. This is a proxy, not a measured coordinator
  configuration. It lacks the custom role and prompts, administrative papercut
  tools, and ACP, GCCP, GitHub, and VM extensions.

## How this relates to token usage

The offline replay measures the serialized first request. Providers transform
that request into model input, and caching changes what reused input costs.
Tau can omit context from WebSocket continuation frames when the provider
already holds it, and the provider can still count that context as cached input.
Use provider usage counts and pricing to compare tokens and cost.

In the live Astra \`lookup\` trials, both modes took four provider requests per
attempt and recorded zero outer tool errors. Exclusive used 1,311 more fresh
and 3,966 more cached input tokens per attempt on average (about 1,319 more
input tokens per request across fresh and cached input), and about 20 fewer
output tokens. Those live counts are consistent with more prefix input under
the narrow benchmark grant. The trials also differed in tool results and
framing, so they don't isolate the prefix's contribution.

A follow-up could test shorter \`exec\` guidance while keeping Lite framing,
grants, model, effort, and the async pipelining instructions fixed. Compare a
lookup, a dependent pipeline, and a longer chain. For each task, measure fresh
and cached input separately for the initial request and continuations.
