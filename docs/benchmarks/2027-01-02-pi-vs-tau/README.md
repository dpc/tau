# Pi and Tau on three Python repairs, 2027-01-02 (UTC)

This benchmark pairs Pi and Tau on three Python repairs across three live
models, in traditional mode and in code mode. It compares the full
configurations and does not isolate the effect of the tool interface.

## Results

See [result totals](results.md) for the side-by-side comparison.

The [per-attempt CSV](trials.csv) includes all scheduled attempts.
To pass, an attempt must finish normally, pass all oracle and regression
checks, and change only the requested files. Each model, harness, and mode
combination has one attempt per task.

Fresh input excludes cached input; output includes reasoning tokens. Counts
come from completed provider responses, including the final answer. The
normalized token-use score is `fresh + cached / 20 + 5 × output`. It does
not reflect model pricing or actual spend.

Wall seconds measure each CLI invocation, excluding setup and grading.
Totals add concurrent client times separately, so they do not measure
the elapsed time of the full run.

## Harnesses and transport

- **Tau:** clean commit `4ce1e2595b2410edb9f683f1e6f4d53a978afbc2`,
  debug build via `cargo build --locked --offline --bin tau -p dpc-tau`.
  Traditional mode uses direct `exec_command` and `apply_patch` plus
  `workdir`, `agent_watch`, `cancel`, `wait`, and blob tools.
  Code mode uses the nested isolated engineer's `exec` and `wait`.
- **Pi:** `@earendil-works/pi-coding-agent` 1.8.0, built by Nix from the
  npm release tarball (SHA-256 SRI
  `sha256-MrC6bcFRpMo+9GOE56YoNd9aeF90+BugzxHXvipdtrw=`). The upstream
  [`v1.8.0` tag](https://github.com/earendil-works/pi/tree/v1.8.0)
  resolves to `867444aa64f64a5dd69efe74a620530fa5fd37ea`. The installed
  package and npm registry metadata have no `gitHead`, so the tarball
  and executable hashes identify the tested build. The tag does not
  establish which source commit produced that build. Traditional mode uses
  `read`, `bash`, `edit`, and `write` directly. Code mode uses Pi's built-in
  extension in exclusive mode over those tools, with no other extensions.
- **Bridge:** Pi controls its own loop, tools, and context replay. A
  benchmark WebSocket adapter forwards through a real Tau Codex provider
  runtime and relays original provider events back to Pi. Tau uses its
  own forwarded Codex route. The standalone bridge was built against Tau
  commit `9249a4a551c29339a6c377fbd4f8eaca79f41722`; it is not part of
  the measured Tau harness commit. The bridge drops the traditional Pi
  tools’ `strict:true` flags while preserving their descriptions and
  parameter schemas. This does not test Pi’s direct provider integration.

[Artifact hashes](provenance.sha256) identify the tested binaries, adapter,
and fixtures. The manifest labels original artifact paths; most of those
artifacts are absent from this report.

## Tasks and grading

Each pair received byte-identical task prompts and baseline files.
Task prompts: [Replica](replica.txt), [Itinerary](itinerary.txt),
[Outage](outage.txt).
Each prompt specified a standalone Python repair, asked for regression
tests, and limited which files the agent could edit. The fixtures had no
Git repositories.

| Task | Requested repair | Oracle checks (in addition to regression) |
| --- | --- | --- |
| Replica | Find the cheapest valid replication tree with deterministic tie-breaking | Core behavior, cycles, ties, differential and scaling checks |
| Itinerary | Find the best valid trip under the transfer and tie-breaking rules | Core behavior, ranking, branching |
| Outage | Correct and speed up outage audits for revised records and inconsistent wiring without changing the API | Corrections, wiring faults, differential and scaling checks |

The grader runs Python `unittest` suites with a 10-second timeout per
suite. It runs hidden behavior checks against the edited implementation and
runs the agent's tests on both the edited and original implementations. The
tests must pass on the edit. On the original, the fail-fast run must reach
an assertion failure; an import error or timeout does not count. The grader
compares the fixture and result trees to check edit scope.

## Schedule and limits

Code mode ran first, then traditional mode. The runner scheduled one pair
at a time. Within each mode, it ran Terra,
then Sol, then Astra. For each model, it ran Replica, then Itinerary, then
Outage. Each trial had a fresh session and cache key, an isolated work tree,
home and temporary directory, and a 240-second deadline. The runner did not
reroll individual attempts.

Both harnesses used the normal forwarded route (not Lite), default service
tier, medium reasoning effort, and automatic reasoning summaries. The
runner checked requested and returned model IDs and exposed tools. No local
inference was used.

## Limits on interpretation

There was one attempt per task in each model, harness, and mode
combination. Both arms in each pair ran concurrently over live transport.
The comparison includes differences in prompts, tools, and runtimes.
Timings include model service and adapter overhead. The run does not
isolate those factors or support statistical claims.

Several attempts tried Git-based inspection even though the fixtures were
not repositories. The CSV counts distinct tool outputs forwarded to the
provider that contain Git’s
`usage: git diff` banner or `not a git repository` error, deduplicated by
call ID. These are indicators of review friction, not a complete census of
Git commands or tool errors. The benchmark does not test edit review in
an initialized repository.
