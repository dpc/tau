# Incident handoff

Use this second parallelism case when known skill names are too easy. From the parent directory (in a checkout `share/evals/parallel`, or `$TAU_SHARE_DATA_DIR/evals/parallel` if readable), run:

```bash
bash trial /absolute/path/to/tau profile/model incident
```

Follow the [same preparation and privacy precautions](../README.md). These are live requests. You can grade retained private results again with `bash incident/grade /absolute/path/to/trial`.

The agent starts with just the incident ID and the path to an on-call guide. The guide shows how to retrieve the alert, rollout, and destination independently. The alert supplies two job IDs, the rollout identifies the effective build, and the destination names a ledger. Each follow-up query needs only its parent result. To complete the handoff, the agent must distinguish actual changes from a stale candidate and reconcile final retries with distinct deliveries.

To pass, the agent must write the expected JSON object to `answer.json`, run all seven valid queries after any prerequisites, and leave the rest of the workspace unchanged. In every tool mode, the grader compares the parsed JSON value from the retained trial's `work/answer.json` and ignores the final chat response. The probe sits just outside the working directory to keep the evidence out of normal discovery. Use it to observe query behavior, not to enforce a security boundary.

`incident.ready` counts up to three independent pairs of initial queries. `evidence.ready` counts up to six pairs of downstream queries. A pair qualifies if both inputs were ready before either query started, so the agent can pipeline queries as results arrive. `overlap` counts eligible pairs that were in flight at the same time. Each query sleeps 500 ms to make concurrency visible. Counts use the first invocation of each valid key.

Check `queries` and `valid` separately; skipped probes and premature or duplicate lookups are not evidence of efficiency. Inspect `calls.jsonl` privately for invalid attempts, extra operations, shell chaining, or errors. An agent that chains a group of queries in one shell command can take as few turns as one that runs them concurrently.

## Example comparison

For these historical runs, we used the original prompt and graded JSON from the final chat response.

Use the revisions, routes, and [variants A and B](../README.md) from the first fixture. Y keeps B and prepends this paragraph followed by a blank line to `crates/tau-harness/src/codemode/prompt.md`:

> For two or more independent commands, use one `exec` call. Start a separate shell handle for each command before waiting on any of them. Use `hs = [tools.exec_command(cmd=c) for c in commands]; results = wait(hs)` if `exec_command` is available, or `hs = [tools.shell(command=c) for c in commands]; results = wait(hs)` for `shell`. Never combine independent commands into one shell string with `;` or `&&`. Keep dependent steps ordered.

On current Tau, use `tools.bash(command=c)` instead of the historical `tools.shell(command=c)`.

We finished the stock runs before testing the variants. The table shows passing handoffs out of all attempts, overlapping pairs out of eligible pairs summed across attempts, and median provider prompt count and invocation time in seconds across all attempts. The samples illustrate how the models grouped queries. They're too small to rank the models by speed.

| Arm | Model | Pass | Incident pairs | Evidence pairs | Prompts | Seconds |
|---|---|---:|---:|---:|---:|---:|
| A | Sol | 3/3 | 0/9 | 0/18 | 4.00 | 12.08 |
| A | Astra | 3/3 | 6/9 | 12/18 | 4.00 | 15.64 |
| A | Qwen | 2/3 | 0/9 | 0/18 | 6.00 | 8.83 |
| B | Sol | 2/2 | 6/6 | 12/12 | 4.00 | 11.29 |
| B | Astra | 2/2 | 6/6 | 12/12 | 4.00 | 13.33 |
| B | Qwen | 0/2 | 0/6 | 0/12 | 7.00 | 13.34 |
| Y | Sol | 2/2 | 6/6 | 12/12 | 4.00 | 10.66 |
| Y | Astra | 2/2 | 6/6 | 12/12 | 4.00 | 13.75 |
| Y | Qwen | 2/2 | 0/6 | 0/12 | 5.50 | 9.29 |

Astra took four prompts in each stock run: guide, incident records, evidence, answer. In the second run, Astra joined each group of lookups with semicolons, and no pairs overlapped. Sol ran lookups in series in every stock trial and overlapped every eligible pair on both variants, with the same prompt count. Qwen ran lookups in series in every arm.

One Qwen A and one Qwen B answer included extra text. A second Qwen B answer matched the oracle, but the agent read the probe source before using the CLI. We added a check for literal `/probe` in tool arguments after spotting this and regraded every run. Review `probe_reference` manually for false positives and other forms of bypass. Keep failures in the denominator; don't count shorter failed runs as improvements.
