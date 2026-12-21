# Compare tool modes

Use [Rust teams](team/README.md) for longer three-agent debugging trials on
historical snapshots of bat and clap.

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

On Linux, live trial runners use util-linux `unshare`, `mount`, and `setpriv`
to try to mount a fresh tmpfs at `/tmp` for Tau and a separate tmpfs at `/tmp`
for grader scripts. The trial directory persists, and Tau can still access the
forwarded provider directory. Keep the candidate, fixtures, tools, and other
dependencies outside `/tmp`. If preflight fails, the runner warns and continues
with shared `/tmp`. Custom team launchers manage their own mounts. Private
mounts reduce accidental file collisions; they don't provide a sandbox.
Neither `--nested=isolated` alone nor setting `TMPDIR` isolates literal
`/tmp` paths.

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

## Compare costs at equal prompt size

Keep each role's tool grants fixed across modes. Estimate prompt-size overhead
offline to separate it from the observed cost difference.

- Record counts by trial, agent, role, model and request. On the initial
  request and whenever compaction or reconnect rebuilds the prefix, break
  input down into messages (including the system/developer prompt) and tool
  declarations. Record total and cached tokens for each segment when available.
  For every request, record fresh and cached input totals, output and
  applicable prices. Retain counts rather than prompt text.
- Match roles and prefix epochs across modes. Where the counts allow,
  separate differences in the static prompt and tool declarations from
  differences in task input and history. Use the smaller measured prefix as
  the reference. In the arm with the larger prefix, subtract the extra input
  cost on each request that uses that prefix, including continuations that
  reuse it via provider state. Use segment cache counts or documented evidence
  about the prefix and cache to split the extra tokens into fresh and cached
  input. Price each at the corresponding rate for that model. If you know
  the size of the difference but not the split, report a range based on
  feasible fresh and cached allocations. If you can't tell whether the
  prefixes differ or by how much, mark the estimate incomplete.
- Report equal-prefix cost alongside observed cost for the same attempts,
  including failed runs. Keep request count, history, output and measured
  time as observed. The estimate adjusts input cost alone; it cannot predict how
  agents would behave with a different prompt or tool inventory.

### Worked example: sequential trials

For scored runs, join the [archived requests][seq-requests] to the
[trials][seq-trials] on `id` to get the mode and model. For request 1, sum the
semicolon-separated counts in `msg_tokens` and add `tool_tokens`. Check
`msg_cached` and `tool_cached` to attribute the cached tokens. The traditional
prefix was 1,642 tokens and the exclusive codemode prefix was 2,975.
The last message grew from 514 to 2,058 tokens while declarations fell
from 944 to 733; the other message counts stayed fixed. The net difference
was 1,333 tokens.

The nine exclusive starts were cold. Each of their 167 continuations
reported at least 2,907 cached tokens without a reconnect. Assume the
entire difference was cached on those continuations. For each exclusive
row, subtract `1333 * rate / 1_000_000` from `usd`, using the model's
fresh input rate on request 1 and cached input rate on continuations. The
[study methods][seq-methods] list the rates. Sum the adjusted and
unadjusted rows by mode:

| Scored runs | Traditional observed | Exclusive observed | Exclusive equal-prefix |
|---|---:|---:|---:|
| Pooled nominal USD | $0.93154740 | $1.01662595 (+9.1%) | $0.93597945 (+0.48%) |

The archive lacks per-segment cache counts for continuations. To bound the
adjustment from request totals alone, let `F` and `C` be a row's reported
fresh and cached tokens. Allocate `max(0, 1333 - C)` to `min(1333, F)` of
the removed tokens to fresh input and the rest to cached input. Reprice
both endpoints on every exclusive row and sum to get an accounting-only
range of $0.69275475–$0.93597945. The all-cached continuation estimate is
the upper endpoint; within these bounds, exclusive may cost less or more
than traditional.

[seq-requests]: ../../docs/benchmarks/2026-12-15-codemode-sequential/requests.csv
[seq-trials]: ../../docs/benchmarks/2026-12-15-codemode-sequential/trials.csv
[seq-methods]: ../../docs/benchmarks/2026-12-15-codemode-sequential/methods.md

## Optional Renference snapshots

Pass Renference's full `/metrics` URL as `--metrics-url` to collect engine
diagnostics with any Bash trial runner, including `parallel/wait/trial`:

```bash
bash parallel/trial "$candidate" "$route" incident \
  --metrics-url http://127.0.0.1:18012/metrics
```

When the engine listens on a Unix socket, add
`--metrics-unix-socket /absolute/path/to/renference.sock` and use
`--metrics-url http://localhost/metrics`. Use a credential-free URL that points
to the engine itself, not a Tau provider export. The runner uses curl and awk
to scrape metrics without proxies, curl configuration, or redirects.

If you supply a metrics URL, the runner attempts a scrape before and after Tau
runs, outside the measured time. It writes \`metrics-before.prom\` and
\`metrics-after.prom\` in the private trial directory when matching samples are
available. It keeps only the last prefill/decode throughput and TTFT gauges,
GPU-busy rejection counter, and reasoning-token counter. Either file may be
absent if metrics are unavailable, a scrape fails, or the run is canceled.
Snapshots do not affect scores, accounting, or exit status.

The gauges describe the most recent completed request; the counters span the
server's lifetime. Other traffic can change both, so use the snapshots for
diagnostics rather than per-trial accounting.

## Offline checks

Before the first review or paid pilot of a new or changed multi-case suite,
run the standalone grader checks and the runner's cancellation check.
Run them from this directory without a provider:

```bash
bash parallel/wait/check   # Wait grader with synthetic trial artifacts
bash parallel/shell-streams/check # Shell stream fixture output and grading
bash check-trial           # Runner options, artifacts, and cancellation
TAU_EVAL_REQUIRE_PRIVATE_TMP=1 bash check-trial  # Require both mounts on Linux
```

`check-trial` needs a C compiler (`${CC:-cc}`). The wait-suite cancellation
check sends `INT` and `TERM` only to the runner PID while a stub CLI is
active. The runner should join the current CLI and any alert controller
before exiting with status 130 for `INT` or 143 for `TERM`. Confirm that no
later case starts and no child remains running. Keep this coverage when you
add another serial suite so canceling a run cannot start another paid trial.

To check the skills grader offline, run `bash parallel/check-skills`.
