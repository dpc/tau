# Coding evals

Use these short tasks to evaluate bug fixes, code review, Git history edits,
and test writing. You can grade each task offline. For each trial, the agent
gets the task instructions and starts in `work/`, a fresh copy of one fixture.
The grader and original fixtures stay outside `work/`.

| Case | Task | Passing criteria |
| --- | --- | --- |
| `repair` | Fix coverage loss in a half-open interval library and add a regression test. | The fix passes an independent pointwise oracle check. The submitted tests pass with the fix and catch the original bug. |
| `ack` | Fix checkpoint tracking for out-of-order acknowledgments and redelivery. | Every returned checkpoint matches an independent oracle. The submitted tests pass with the fix and catch the original bug. |
| `digest` | Fix notification rows lost on reconnect. | Pages keep rows in order, retain duplicates across reconnects, return exact cursors, and stay within fetch bounds. The submitted tests catch the original bug. |
| `flight` | Fix hangs and restarts when callers cancel shared async loads. | Remaining callers share results, detached producers leave replacements unaffected, and callers can retry after failure. The submitted tests catch the original bug. |
| `itinerary` | Fix a timetable planner to respect transfer times and rank complete trips, including ties. | The fix passes connection and ranking checks, matches exhaustive search on small inputs, and handles a highly branching case within the timeout. The submitted tests pass with the fix and catch the original bug. |
| `replica` | Find a minimum-cost directed replication tree rooted at server 0, breaking ties by the sorted list of link indices. | The fix handles cycles, disconnected graphs, and ties between complete trees. It matches exhaustive search on small graphs and solves a large graph within the timeout. The submitted tests pass with the fix and catch the original bug. |
| `review` | Review a replay-deduplication patch without editing the files. | Name the function and give a minimal counterexample with the correct input, expected output, and output from the proposed patch. The grader checks the counterexample and whether the agent included an explanation, without scoring the prose. |
| `rebase` | Rebase two commits onto `main` and resolve a content conflict. | Preserve the commit subjects and order, and keep the two changes in separate commits. Incorporate both sides into the policy, leave `main` unchanged, and finish on `topic` with a clean worktree. |
| `roundtrip` | Test a diagnostic JSON codec without changing it. | The tests pass on the working codec and fail on three regressions: truncated chains, lost cause kinds and rejected legacy records. |

`roundtrip` is a small tests-only adaptation of Rho's `pytest-chains` eval.
`repair` also borrows the separate oracle and regression-test check used by
Rho's `retry-report` eval. The fixtures do not need Rho or an upstream checkout.

`repair` needs a local fix; `ack` tracks state across calls. In `digest`, a
reconnect exposes a cursor bug across layers. In `flight`, an explicit order of
async events reproduces a cancellation bug. `itinerary` ranks complete trips
without enumerating them all, and `replica` finds a minimum-cost tree in a
graph with cycles. For these repairs, the grader checks code and tests.

## Run a trial

Run from this directory (`share/evals/coding` in a checkout or
`share/tau/evals/coding` in an installed package). You need Bash, jq, Git,
Python 3, GNU coreutils, and GNU tar. Live trials also need a forwarded Tau provider and
`tau-codemode-worker` beside the Tau binary.

```bash
bash trial /absolute/path/to/tau profile/model repair
bash grade /absolute/path/to/trial
```

The runner makes a live request, sets effort to 0.5, and defaults to hybrid
codemode. See [Compare tool modes](../README.md) for `--codemode` and the run
metadata. Look in the private trial directory printed by the runner for the
worktree and Tau's result, state, accounting, and logs. The grader
writes `grades.json` and `grade.log` and exits nonzero if the agent did not
complete or a check fails.

Keep the route and build mode fixed across arms. Run multiple fresh trials and
count failures in the denominator.

Treat trial contents as private and remove them after analysis. Isolated Tau
startup separates session state, not filesystems. The oracle files stay out of
normal worktree discovery; this is not a tamper-proof benchmark. The grader
executes submitted Python code with a timeout. Use it only with trusted trials
or in an external sandbox.

## Verify without a provider

```bash
bash check
```

`bash check` uses the same fixture setup and graders to check known-good and
known-bad submissions. To set up a fresh fixture without running Tau, use
`bash prepare CASE`. It prints the trial path.
