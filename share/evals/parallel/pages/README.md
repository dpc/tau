# Paginated bulk reduction

The agent computes one small aggregate from six lookups: three pages for each
of two depots. Within each depot, the agent uses the cursor from the previous
result to fetch the next page. Records overlap across depots and pages, so the
agent resolves numeric revisions before filtering for settled rows. The offline
check recomputes the frozen answer in `expected.json` by sorting by ID and
descending numeric revision. It also checks that omitting any page changes
the answer.

From `share/evals/parallel`, run `bash trial /absolute/path/to/tau profile/model
pages --codemode false` and repeat with `--codemode true`. These send live
requests; follow the [paired trial procedure](../../README.md) and check that
shell access works in both modes. Use `bash pages/check` for offline controls,
or `bash pages/grade /absolute/path/to/trial` to regrade an existing trial.

To pass, the agent must return the exact parsed JSON object, complete all six
lookups, and leave both the probe and wrapper intact. The first call for each
dependent key must start after its predecessor completes. The agent can retry
an interrupted call and use scratch files. `queries` includes invalid attempts;
`retries` counts repeated starts for valid keys; `missing` lists keys with no
starts. `valid` counts completed keys whose first starts were in order. The
grader rejects absolute paths to the protected probe. Review any
`probe_reference` flag privately before counting a pass: `../probe` can also
name a scratch file when the command changes directories. Inspect traces for
other bypasses the flag misses. The logs are not a security boundary.

Compare pass rates first. When both runs in a pair pass, compare input (track
cached input separately), output, provider prompts, elapsed time, and query
counts. Check `provider_prompt_incomplete` and `usage_missing_occurrences`
in the agent's `accounting.jsonl` summary before comparing token totals. For
cost per solve, divide the spend for all attempts in the arm by the number of
passes, including failed attempts in the spend. Check `provider_prompt_incomplete`
and `cost_missing_occurrences` for each attempt; report unavailable totals as
unknown.

Classify private traces as shell reduction, codemode VM reduction, raw pages
passed to the model, or mixed/unknown. Use `agent trace --format agent-tools-jsonl
--mode full` to distinguish trace preview clipping from tool truncation. Note
mode prompt overhead, files saved or reread, and any reuse of
bindings across snippets. `exec_calls` counts outer wrappers, not lookups.
The agent can reduce the data in a shell loop in either arm. A difference
between modes does not isolate the effect of VM persistence. This case has no
concurrency score.
