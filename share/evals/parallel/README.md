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

The default skills case uses the same task, fixture, and grading criteria in
all three tool modes. The eval sets up the isolated agent with the fixture's
four skills, which the agent discovers in its copy of `work/.agents/skills`.
For other tool-mode comparisons, use
[incident](incident/README.md) for lookup overlap or [pages](pages/README.md)
for bulk reduction. Use the [shell stream cases](shell-streams/README.md) to
compare stdout and stderr handling across tool modes or shell result formats.
Run the [wait suite](wait/README.md) to test recovery when a
command runs long without output. The default run includes that case, an overlap
case, and a private CLI alert case.

The runner prints a private trial path. Isolated startup does not isolate the
filesystem, so keep the trial directory private, especially `state`,
`calls.jsonl`, and the logs. Delete the directory after analysis. To inspect an
existing trial of the default skills case, run
`bash grade /absolute/path/to/trial`. Exit code 1 means the recorded task failed.
Exit code 2 means the grader skipped grading because the skill record was
missing or inconsistent. Keep the accounting for both outcomes. The grader
checks the best-effort session diagnostics against the outer call trace and
rejects known log drops, though some dropped rows may go undetected.

## Interpret grades

- `answer` checks the four lines after trimming only surrounding whitespace.
  `skills` requires exactly one successful load per requested name, counting
  both direct calls and children of `exec`. To verify nested calls, match
  starts to terminal results in `state/sessions/<session>/events.jsonl`.
  `calls.jsonl` records only provider declarations. The fixture observes
  behavior but isn't tamperproof.
- `skill_widths` counts successful exact-name direct loads by response;
  `shell_widths` counts declared direct shell calls. `[4]` means four in
  one response; `[1,1,1,1]` means one in each of four
  responses. These arrays don't show whether different tool types shared a
  response. `exec_calls` counts wrappers, and `nested_skills` counts
  successful exact-name loads inside them.
- `lookup_peak` measures overlap using paired helper starts and ends. It's
  `null` if those pairs are missing or invalid. The helper sleeps 300 ms so
  you can see the overlap. A single shell call with peak 1 can hide serial
  reads. Peak 4 can come from four direct calls, one concurrent shell
  command, or one `exec` that starts all calls before awaiting any results.
  Check the call arguments to tell them apart. The helper's sleep doesn't represent
  the cost of real workloads.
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

## Sustained incident investigation

Run `bash trial /absolute/path/to/tau profile/model cascade --codemode true`
to trace ten linked incidents. The agent has 300 seconds to follow the chain
and reconcile 70 lookups. Each independent lookup takes half a second.
The grader checks the order of the report, the dependencies, and whether
the agent made all required lookups and left the worktree otherwise
unchanged. It flags references to the probe.

Use 90 possible pairs as the denominator for `overlap`: three pairs among
initial lookups and six among follow-ups per incident. Keep failures in
the denominator. `ready` counts pairs whose inputs were available before
either lookup started. Only first attempts earn credit.

Look for repeated or invalid queries. Check the call arguments to
tell whether one shell call ran concurrent commands or the snippet started
multiple tool futures. Run `bash cascade/check` to check the grader offline.
