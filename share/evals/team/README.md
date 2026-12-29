# Historical Rust team evals

Compare tool modes on longer Rust debugging tasks. Collect statistics for
the whole team, including failed runs, and use correctness checks as a
secondary diagnostic.

- `bat`: ANSI styles disappear on wrapped lines
  ([upstream fix](https://github.com/sharkdp/bat/pull/4218)).
- `clap`: man page synopsis makes required groups look optional
  ([upstream fix](https://github.com/clap-rs/clap/pull/6457)).

## Prepare without a provider

Run the commands from this directory on Linux with Bash, GNU coreutils, tar,
diff, find, Git, jq, Cargo and Rust (tested with 1.100.0 on x86-64 Linux).
Put the compiler itself on `PATH` rather than a rustup shim that needs `HOME`.

```bash
export TAU_TEAM_CACHE=$(mktemp -d "$HOME/tau-team.XXXXXXXX")
bash cache bat
bash cache clap
bash prepare bat  # optional; prints a fresh private trial directory
bash check bat
bash check clap
```

Build the cache once per host and toolchain combination. `common` pins the
commits and tree IDs. `cache` fetches the pinned commit, checks the tree,
exports a Git archive without history, and fetches locked host dependencies
into a dedicated Cargo home. Use a trusted private cache outside the project.
To invalidate it, delete and rebuild it.

`check` requires the independent oracle to fail on the base and pass on the
upstream fix. The test suite must pass on both. To use a local clone instead of
GitHub, pass its absolute path after the case to `cache` or `check`. Cargo may
need the network during setup.

## Run one live trial

Use a forwarded provider (`TAU_FORWARDED_CONFIG_DIR`) and a native Tau
binary that includes code mode. See [Compare tool modes](../README.md).
Each trial uses provider tokens.

```bash
bash trial /absolute/path/to/tau profile/model bat --codemode false
bash trial /absolute/path/to/tau profile/model bat --codemode true
```

Each trial starts cold with copies of the snapshot and Cargo home. The cache
stays outside `work/`. Cargo runs offline with three jobs and with debug info
and incremental builds disabled. The lead must assign the code fix to a fixer
and the tests to a tester, then integrate and verify their work. All roles use
the same route and mode, with effort set to 0.5. Only the lead can start agents.
Keep `TEAM_TIMEOUT` (default `1200s`), toolchain, CPU allocation and sandbox
identical in both arms.

**Run in a disposable sandbox.** The prompt forbids looking outside the
snapshot. Isolated Tau startup and Cargo offline mode do not enforce filesystem
or network isolation. Both trial and grader execute submitted code. Keep
credentials, cache, other runs and solutions inaccessible to agents. Use a
fresh keyless provider relay and private paths. If supplying external sandbox
launchers, set both absolute paths:

- `TEAM_LAUNCHER`: receives the trial directory followed by Tau and its argv
  in `work/` with a minimal environment. Expose only required tools, trial
  paths and forwarded provider endpoint to this sandbox.
- `TEAM_GRADER_LAUNCHER`: receives the trial directory followed by `bash`,
  absolute grade script and trial directory. Provide the fixture and
  `TAU_TEAM_CACHE` read-only, writable trial directory, and no provider access.

## Read results

The runner prints the private trial path. Alongside the [common
artifacts](../README.md), look in `summary.json` for wall time in milliseconds,
measured with Linux `/proc/uptime` (10 ms resolution). The measurement spans
the invocation, including any launcher, startup, shutdown and export.
Preparation and grading are outside that interval.

`team` covers all agents; `children` is the descendant subset. `prompts` counts
ordinary provider starts including continuations; `turns` counts outer turns.
`tools` counts dispatched calls. Sum `agent_summary` once per agent plus
standalone compaction attempts for usage and estimated cost. `sent` includes
`cached`; `received` is output. Divide `picodollars` by 10^12 for USD. Treat
null totals as unknown. Report missing evidence and incomplete counts.

Check `team.models`, `settled_roster` (three agents, each with turns, all
settled), exit statuses and `result.json`. Root success and a settled roster
alone don’t establish that both workers finished their tasks. Audit role
identities (`agent-context-jsonl`), terminal responses and contributions
in retained private state with [agent trace](../../../docs/agent-trace.md). Keep raw
journals, accounting and logs private; remove trial directories after analysis.

`grades.json` records the independent oracle and candidate suite exit codes
and whether tests changed. The grader runs the oracle on a pristine archive,
substituting only the submitted package’s `src/`. It then runs the task command
on the submission. Each check uses a fresh target and a 600s timeout.
See `oracle.log`, `suite.log` and `tests.diff`. Inspect the test changes for regression coverage.
Regrade with `bash grade /absolute/trial` in the sandbox. Runner success requires Tau
success, both checks passing and test edits. Record team adherence separately.

Run trials one at a time. For each model and task, collect at least three
fresh pairs in this order: false/true, true/false, false/true. That makes at
least 12 trials per model across the two tasks. Keep pilot runs separate. Before comparing
arms, check the fixture, prompt, and binary hashes.

For each model and task, report each pair and the median paired deltas for
wall time, cost, tokens, prompts, turns and tool calls. Include descendant
shares, team adherence, grades, failures and timeouts. Count all attempts,
including failed runs. Report missing observations as unknown, not zero.
