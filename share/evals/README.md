# Compare tool modes

The [coding](coding/README.md), [parallel](parallel/README.md), and
[status](status/README.md) trial runners accept `--codemode false|true|hybrid`.
Use `false` for traditional tools or `hybrid` for traditional tools plus `exec`.
With `true`, agents call `exec` and native controls directly if their role grants
them. They call provider-hosted search directly if web policy selects it and use
the Python catalog for other eligible tools.
Pass the native Tau binary from the build or package, not
a shell launcher. Symlinks to the binary work. For `true` or `hybrid`, the
runner checks for an executable `tau-codemode-worker` beside that binary.
Use Bash, jq, GNU coreutils, and GNU tar. If tools differ by route, check the tool
declarations and use the shell entry named for that route.

Record any tools that strict codemode cannot reach. On builds that support
`tools.skill`, apply the same grading criteria to the four exact skill loads
in each mode of the default parallel case. Use `incident` to compare lookup
overlap and `pages` to compare reduction across dependent lookups.

For a paired comparison, hold the binary, worker, provider route, case or
variant, and extra flags such as `--scope` fixed. From this directory:

```bash
candidate=/absolute/path/to/tau
route=profile/model
bash coding/trial "$candidate" "$route" digest --codemode false # A
bash coding/trial "$candidate" "$route" digest --codemode true  # B
```

These commands send live requests. Run one private trial at a time, alternating
the order by pair (AB, BA, AB, BA). Report results separately for each model and
case, and keep failed attempts in the denominator.

Without `--codemode`, coding and parallel use `hybrid`, and status uses the
candidate default (`false` on stock Tau). Set the mode in both status arms to
fix effort at 0.5. Coding and parallel set effort to 0.5 in both arms.

Before comparing results, check `run.json` beside `nested.yaml`. Look there for
the runner's mode, route, effort setting (`null` uses the candidate default),
timeout, scope flag, and case or variant. The file also records hashes of the
binary, the sibling worker if present, the suite and shared runner files, and
the exact task input (`task.txt`). `fixture_base_revision` records Git `HEAD`
for a tracked checkout. Use `fixture_sha256` to identify the actual files,
including local edits, or to compare installed or copied fixtures.

Check `tau-exit-status` for Tau's return code if Tau ran, and
`runner-exit-status` for the runner's return code, which also covers setup and
grading failures. Keep the status files with the grader and accounting outputs.
Keep `work/answer.json` from `parallel` trials of `ledger`, `export`, and
`incident` so you can regrade them. In every tool mode, the grader requires a
successful Tau invocation, compares the parsed JSON value, and ignores the
final chat response.

Example report layout (placeholders, not results):

| Route | Case | Mode | Pass / trials | Median elapsed s | Input tokens (cached) | Output tokens | Cost / pass |
|---|---|---|---:|---:|---:|---:|---:|
| `profile/model` | `digest` | `false` | — | — | — | — | — |
| `profile/model` | `digest` | `true` | — | — | — | — | — |

Keep cached input separate from uncached input when reporting costs. For
unpriced local routes, report time and tokens instead of nominal dollar
estimates. Note failures and missing capabilities alongside the aggregates.

## Offline checks

Before the first review or paid pilot of a new or changed multi-case suite,
run the standalone grader checks and the runner's cancellation check.
Run them from this directory without a provider:

```bash
bash parallel/wait/check   # Wait grader with synthetic trial artifacts
bash parallel/shell-streams/check # Shell stream fixture output and grading
bash check-trial           # Runner options, artifacts, and cancellation
```

`check-trial` needs a C compiler (`${CC:-cc}`). The wait-suite cancellation
check sends `INT` and `TERM` only to the runner PID while a stub CLI is
active. The runner should join the current CLI and any alert controller
before exiting with status 130 for `INT` or 143 for `TERM`. Confirm that no
later case starts and no child remains running. Keep this coverage when you
add another serial suite so canceling a run cannot start another paid trial.

To check the skills grader offline, run `bash parallel/check-skills`.
