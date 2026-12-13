# Parallel tool calls

Use the same user task to compare how Tau binaries with different **system prompts** group independent tool calls. The task names four skills and leaves call grouping to the agent. Each lookup depends only on its own skill, so the agent can start it before loading the other three.

## Run

With a forwarded provider, run this from `share/evals/parallel` (or `share/tau/evals/parallel` in an installed package):

```bash
bash trial /absolute/path/to/tau profile/model
```

The runner makes live requests, sets effort to 0.5, and defaults to hybrid
codemode. Put `tau-codemode-worker` beside the binary and make Bash, jq, awk,
diff, GNU coreutils, and GNU tar available. See [Compare tool modes](../README.md) for
`--codemode` and the run metadata.

For the system-prompt comparison below, keep the route and build mode fixed
across arms. Compare token counts and cache hits alongside elapsed time.

To compare tool modes, use [incident](incident/README.md) for lookup overlap
or [pages](pages/README.md) for bulk reduction.

The runner prints a private trial path. Isolated startup does not isolate the filesystem. Keep the directory private, especially `state`, `calls.jsonl` and logs, and delete it after analysis. Run `bash grade /absolute/path/to/trial` to inspect an existing trial of the default skills case. The grader fails the run for missing artifacts, invalid lookup pairs, incorrect skill names, a changed file tree or an incorrect answer. Review failures separately so you don't mistake skipped work for a speedup.

## Interpret grades

- `answer` checks the four lines after trimming only surrounding whitespace. `skills` checks four successful calls by exact name. Review `calls.jsonl` privately to confirm the interfaces used, skill results, retries or failed commands. The fixture observes behavior; it isn't tamperproof.
- `skill_widths` and `shell_widths` count calls in each response that used that tool, in order. `[4]` is one batch; `[1,1,1,1]` means four responses. These arrays don't show whether different tool types shared a response. A shell chain or an `exec` snippet may contain several operations. `exec_calls` counts wrappers only.
- `lookup_peak` measures overlap from paired helper starts and ends. The helper sleeps 300 ms to make overlap observable. One shell call with peak 1 can conceal serial reads. Peak 4 can come from four direct calls, one concurrent shell command, or one `exec` that starts all handles before waiting. Inspect arguments to distinguish these. Don't extrapolate the sleep cost to real workloads.
- `prompts` counts provider prompts, including the prompt that produces the final answer. `invocation_us` includes harness shutdown and accounting export and excludes offline grading. Sent tokens include cached tokens. Tau estimates cost.

## Example comparison

At revision `b2b68de0`, we ran three trials per row with `gpt-6.2-sol`, `gpt-6.3-astra`, or `qwen4-35b-iq6`. We used the same task and opened a fresh session for each trial. We ran stock first, then built each variant by replacing only the parallel-capable paragraph in `crates/tau-harness/prompts/system-prefix.hbs`. We checked the initial requests: the tool definitions and the rest of the system prompt matched. To repeat the comparison, use these replacements:

- B: At each step, issue all independent calls whose inputs you know in the same response, including skill loads, reads and messages. After discovery, batch the newly ready calls again. Use separate calls rather than chaining independent shell commands serially. Keep dependent or conflicting operations ordered.

- C: Maximize parallel tool use. Tau runs calls in the same response concurrently. Always issue every independent call you can make now in one response. For example, load all known skills together, then read all newly identified files together. Use separate concurrent calls instead of serial shell chains. Wait for results only when needed; keep dependent or conflicting operations ordered.

- X: Before each tool response, ask: which calls can I start now? Issue ALL independent calls together in that response. Tau runs them in parallel. For example, given three skill names, emit three `skill` calls in your first response. Given three independent commands, emit three shell calls in one response, not one command joined with `;` or `&&`. Repeat after discovery. Order calls that depend on earlier results or could conflict.

A is stock. “Exact”, “Skills4” and “Peak4” count trials with the exact answer, all four skills issued together and all four lookups in flight together, respectively. Prompts and invocation seconds are medians across all attempts, including formatting failures.

| Arm | Model | Exact | Skills4 | Peak4 | Prompts | Seconds |
|---|---|---:|---:|---:|---:|---:|
| A | Sol | 2 | 1 | 1 | 9 | 19.63 |
| A | Astra | 3 | 3 | 3 | 3 | 12.25 |
| A | Qwen | 3 | 3 | 0 | 3 | 4.87 |
| B | Sol | 3 | 2 | 2 | 3 | 9.34 |
| B | Astra | 3 | 3 | 3 | 3 | 12.7 |
| B | Qwen | 3 | 3 | 0 | 3 | 4.27 |
| C | Sol | 3 | 1 | 1 | 9 | 19.37 |
| C | Astra | 3 | 3 | 3 | 3 | 11.47 |
| C | Qwen | 3 | 3 | 0 | 3 | 4.09 |
| X | Sol | 2 | 1 | 1 | 9 | 19.12 |
| X | Astra | 3 | 2 | 3 | 3 | 13.06 |
| X | Qwen | 3 | 3 | 0 | 3 | 3.99 |

Trailing spaces on individual lines caused both exact-answer failures. Three samples per row show how strategies varied but are too few to establish a winner. Sol batched both waves twice with B and once with A. Astra achieved full overlap on stock. Qwen used one serial command for all four lookups, even with the explicit shell example. The three-prompt count alone hid that serial work.
