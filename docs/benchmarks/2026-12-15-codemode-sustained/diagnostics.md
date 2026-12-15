# Sustained request and tool-call diagnostics

[Run results](README.md) · [Methods](methods.md) ·
[Earlier offline request-size study](../2026-12-15-codemode-matched/cloud-request-size.md)

## Provider requests

[Request rows](requests.csv) join metered token usage, byte counts from compact UTF-8 serialization, routing and timing metadata, and outer error counts. They contain
no wire bodies or model responses. The 36 cloud runs recorded 210
requests, 36 WebSocket upgrades, 174 continuations using
`previous_response_id`, and no silent reconnects. The first exclusive
request included 1,335 additional provider input tokens for each matched
cloud configuration: +1,546 from the main developer message (514 to 2,060),
−211 from tool declarations (944 to 733), and no other changes in token
attribution. That is 1,824 to 3,159 total input tokens for the consumer
bundle and 1,709 to 3,044 for algorithms. These are provider token counts,
not JSON byte counts. The split between cached and fresh input can differ at the same total.

## Cloud tool errors and recovery

- **Bare Python `apply_patch` in Sol exclusive:** Sol02, Sol03, Sol05, Sol08,
  Sol10, and Sol11 produced one unbound bare call each. Each recovered with
  `tools.apply_patch` on the next request and passed its bundle. AST comparison found the patch payload unchanged in
  three of the six cases. For shapes, dispatch evidence, and recovery timing,
  see [patch recoveries](patches.csv) and [dispatch summaries](dispatch.csv).
- **Separate Python syntax error:** Sol11 request 6 embedded triple double
  quotes inside a triple-double-quoted patch literal while calling
  `tools.apply_patch`. The parser rejected the source before dispatch.
  Sol11 recovered on request 7. This is separate from the bare-name issue.
- **Git probes outside a repository:** The run owner’s offline shell-result
  audit reported nonzero exits from direct `git status` or `git diff` on
  three traditional attempts: Astra01, Astra06, and Astra09. The archived
  outer call rows do not contain shell exit codes. The audit also reported
  nonzero unit-test exits (five Astra and nine Sol), which are not evidence of
  broken tool invocation. Nested tool starts are visible; nested outcomes
  are not comprehensively recorded.
- **Error-associated output:** 9,301 tokens (33.6% of Sol exclusive output) and
  $0.09301 in estimated output cost were on the seven responses with at least
  one outer error. Those are whole-response counts, not estimates of avoidable
  tokens or causal impact.

The [outer call rows](calls.csv) retain categories and counts without tool
arguments, raw errors, or paths from the private workspaces. The two incomplete
Qwen attempts also logged `unbound_asyncio`, `SyntaxError`, `missing_shutil`,
and `AttributeError`. These errors belong to the local-route results, separate from the Codex
compatibility findings. The records describe the frozen benchmark revision;
the benchmark did not test subsequent fixes.
