# Status trailers in exact-answer tasks

Use this eval to check whether Tau asks the model for a status update after a
tool call and whether the model replies with just the expected name.
The model must write the ranked totals to `ranked.tsv` and reply with the
winning name alone. The input has no ties.

## Run a trial

You'll need Bash, `jq`, GNU coreutils, GNU tar, a shell with a forwarded Tau
provider, and a candidate Tau that supports `exec --nested` and
`--accounting-file`. Record the candidate revision and `tau --version`. Keep
the model and provider route fixed when comparing builds or variants.

Find this fixture under `share/evals/status` in a checkout or
`share/tau/evals/status` in an installed package. If Tau sets a readable
`TAU_SHARE_DATA_DIR` in your shell, use `$TAU_SHARE_DATA_DIR/evals/status`.

```bash
fixture=/absolute/path/to/status
candidate=/absolute/path/to/tau
route=your-profile/your-model
"$candidate" --version
bash "$fixture/trial" "$candidate" "$route" base
```

Each trial sends **live model requests** and prints the path to a new private
artifact directory. By default, the runner changes only the model selection in the
harness config and leaves normal tools, status, pacing, and effort policy
enabled. To compare tool modes at the same effort (0.5), set `--codemode` in
both arms. See [Compare tool modes](../README.md).

Isolated startup is not a filesystem sandbox. Keep the artifacts private and
delete them after analysis.

For a small comparison, run `base hint hint base base hint` in order, one
variant per trial, or choose your own schedule. `base` leaves the task prompt
unchanged. `hint` tells the model to use a hidden status trailer on success.
Run `adjacent` separately to test the added requirement that the trailer
follow the answer without a blank line.

To collect upstream usage too, pass `--scope` after the variant. This requires
`curl` with Unix-socket support and a publisher with the
[forwarded usage API](https://github.com/dpc/tau/blob/master/docs/providers.md#enforcement-and-measurement).
The runner creates a fresh measurement scope, points a private copy of the
profile at it, saves `usage.json`, and requests scope deletion on exit.
Without `--scope`, the run uses the forwarded profile as published.

## Read the results

Read `timing` for the candidate's runtime in seconds, excluding setup and
grading. In `grades`, check three results: successful execution, whether the
JSON answer matches `oak`, and whether `ranked.tsv` matches byte for byte. The
grader trims surrounding whitespace only when checking the answer. Inspect
`result.json` for the original answer, including any whitespace left by a
status trailer. The runner exits nonzero if any check fails, even if Tau exits
zero. Inspect `result.json` and `stderr.log` for execution failures.

```sh
cd /path/to/private/trial
cat timing grades
jq '{ok,answer,error_kind:.error.kind}' result.json
jq -c 'select(.record_type=="provider_prompt") | [.outer_turn_id,.agent_prompt_id,.retry_successor_agent_prompt_id,.final_status_disposition,.at_us,.terminal_at_us,.prompt_sent_tokens,.prompt_cached_tokens,.response_received_tokens,.estimated_api_cost_picodollars]' accounting.jsonl
jq 'select(.record_type=="agent_summary")' accounting.jsonl
# With --scope:
jq '{baseline_in_flight,in_flight,totals}' usage.json
```

Before comparing one-tool runs, check that each has one settled outer turn and
one completed tool. Look for `challenged` on the withheld response. That
disposition alone doesn't indicate a new outer turn. Match retries by successor
ID.

If one accepted prompt follows the challenge with no other activity, measure
two intervals: from the challenged prompt's terminal to the follow-up's start,
and from the follow-up's start to its terminal. Trace timestamps use
microseconds. Acceptance alone doesn't tell you which status the model set.

Report the follow-up's usage separately; the agent summary already includes it.
Count cache hits as part of input and treat missing measurements as unknown.
Compare settled upstream counters on their own, apart from local usage.
See [Agent traces](https://github.com/dpc/tau/blob/master/docs/agent-trace.md)
for diagnostics and trace details.
