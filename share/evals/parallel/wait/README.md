# Waiting on a command

Use the wait suite to check whether an agent gets the correct result once
when a command that looks quick runs long. The suite also checks whether the
agent can overlap independent work and respond to an alert while the original
command runs.

From `share/evals/parallel`, with a forwarded provider:

```bash
bash wait/trial /absolute/path/to/tau profile/model --codemode true
```

The runner sends live requests. By default, it runs all five cases in sequence
with strict codemode and effort 0.5. Pass a case name after the route to run that
case on its own. Each trial has a 120-second cap and a private artifact directory.

| Case | Setup | What to check |
|---|---|---|
| `quick` | Silent 0.5-second check | Baseline cost and prompt count. |
| `surprise` | Same prompt, silent 23-second check | Recovery after the automatic quiet fallback. |
| `expected-long` | Same 23-second check, duration cue | Whether the cue changes the wait choice or saves a prompt. |
| `overlap` | Same cue, independent ledger query | Both results arrive, with real overlap between the lookups. |
| `interrupt` | Same prompt as `expected-long`, alert after the check starts | The agent acknowledges the alert before the check finishes. |

Keep `surprise` and its baseline, `quick`, in routine comparisons. Report them
separately: their byte-identical prompts let you compare recovery behavior
without introducing a duration cue. To compare automatic scheduling with a
build that offers `wait_seconds`, hold route, effort, case, and fixture hash
fixed and alternate which build goes first. Grade the behavior regardless of
which option the agent chooses.

In strict codemode (`true`), the agent can make multiple calls per response.
The agent calls native controls, including `wait`, directly if the role grants
them. It also calls provider-hosted search directly if web policy selects it.
For other eligible tools, the agent calls tools from the Python catalog and
uses `await f` in the same VM to collect the tool future's result.

`grades.json` separates JSON correctness, lookup evidence, and timeliness.
`call_widths` counts outer declarations per response, and `multi_call_escape`
identifies responses that issued more than one call. The `exec` entries record
the VM, explicit option use, and linked timing intervals when present. `null`
means unavailable, not zero. Use the lookup log for overlap and alert latency:
outer call widths alone cannot distinguish a single Python batch from multiple
VMs or nested serial shell calls. The alert driver writes `alert-send` just
before sending the CLI message and saves its return status. An injection error
is infrastructure failure; a model that never starts the check has failed the
task.

Keep failed trials in the denominator. Use the status files, prompt count,
elapsed time, token counts (including cache hits), and estimated cost to explain
the result. The runner keeps probe records and available call and accounting
data even when Tau exits unsuccessfully. The grading is a behavior check, not
a filesystem sandbox: keep the artifacts private and delete the trial directory
when done.

Run `bash wait/check` to exercise the grader without a provider or timed sleeps.
