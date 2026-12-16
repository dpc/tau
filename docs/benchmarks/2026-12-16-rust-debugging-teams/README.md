# Historical Rust debugging teams — 2026-12-16

We compared traditional tools with exclusive Python code mode on two
historical Rust bugs: lost ANSI styles in wrapped `bat` output and
required groups rendered as optional in `clap_mangen` man pages.
In each trial, two agents handled production and regression-test work.
A lead integrated and verified their work. All three agents used the
same model. The main study ran three fresh pairs per task and model,
for 36 attempts. Four earlier Terra feasibility attempts form a separate
pilot.

## Whole-team results by model

Each row compares traditional → exclusive. Time, nominal cost, inference
requests, and outer turns are whole-team means per attempt; tool errors
and strict team passes are totals. Each model has six attempts per arm.
Wall time spans the invocation and export, not setup and grading.

| Model | Wall time (s) | USD | Inference requests | Outer turns | Tool errors | Strict passes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 99.71 → 113.20 | 0.06451 → 0.07323 | 37.33 → 39.00 | 3.67 → 3.67 | 5 → 3 | 3 → 3 |
| Sol | 159.05 → 142.75 | 0.27389 → 0.23769 | 50.83 → 50.67 | 3.67 → 3.33 | 4 → 4 | 6 → 6 |
| Astra | 119.99 → 115.29 | 0.59781 → 0.59623 | 36.00 → 35.33 | 3.17 → 3.50 | 0 → 1 | 6 → 6 |

The study recorded 1,495 inference requests, 126 outer turns, and
$11.06016 nominal cost. Workers generated 934 requests (62.5%) and
accounted for $7.08536 (64.1%). The [model breakdown](by-model.csv)
also includes tokens, tool actions, provider time and worker metrics.

### By model and task

Each row has three attempts per arm. For Sol, exclusive mode was faster
in all three `bat` pairs and slower in two of three `clap` pairs. Median
paired wall-time changes were −34.04 s for `bat` and +24.78 s for `clap`.
Nominal cost rose in all six Terra pairs and fell in five Sol pairs and
two Astra pairs. These results describe the two workloads; they do not
estimate speed or cost in general.

| Model | Task | Wall time (s) | USD | Inference requests | Outer turns | Tool errors | Strict passes |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | `bat` | 113.17 → 127.56 | 0.07148 → 0.08049 | 38.67 → 42.00 | 3.33 → 4.00 | 2 → 1 | 0 → 0 |
| Terra | `clap` | 86.26 → 98.85 | 0.05754 → 0.06597 | 36.00 → 36.00 | 4.00 → 3.33 | 3 → 2 | 3 → 3 |
| Sol | `bat` | 188.09 → 151.85 | 0.30402 → 0.24939 | 51.67 → 50.00 | 3.33 → 3.33 | 2 → 2 | 3 → 3 |
| Sol | `clap` | 130.01 → 133.64 | 0.24376 → 0.22599 | 50.00 → 51.33 | 4.00 → 3.33 | 2 → 2 | 3 → 3 |
| Astra | `bat` | 135.52 → 132.18 | 0.66304 → 0.66029 | 38.67 → 37.00 | 3.33 → 3.33 | 0 → 1 | 3 → 3 |
| Astra | `clap` | 104.46 → 98.41 | 0.53258 → 0.53217 | 33.33 → 33.67 | 3.00 → 3.67 | 0 → 0 | 3 → 3 |

## Check outcomes and tool failures

- **Raw versus post-hoc grade.** All 36 attempts finished with both
  workers, a passing candidate suite and changed tests. The raw independent
  oracle rejected six `bat` attempts (all Terra, three in each arm):
  it expected exact ANSI replay while the candidates emitted different
  sequences. A separate offline replay normalized the sampled representations
  described in [methods](methods.md) and accepted all eight probes for all
  18 `bat` attempts. In one probe, normalization relaxed a style distinction
  by accepting preserved curly underline (`4:3`) as plain underline.
  The raw score of 30/36 remains the primary grade;
  the adjusted team score was 36/36. The replay does not establish equivalence for
  every input or terminal. The pinned upstream fixes passed the independent
  fixtures before the live study.
- **Outer tool errors.** Thirteen of 17 failures were selector-free
  `wait` calls with no outstanding tool to join. Three other calls used the
  wrong wait field, malformed Python or a mismatched patch. One dev-build
  worker hit its 250 ms interpreter feed limit during an Astra diff. An
  offline optimized-worker run completed the same comparison in about
  51 ms. The attempt stays in the main results. Excluding its entire
  pair shifts Astra `bat`'s paired median from +19.39 s and +$0.04108
  to −14.72 s and −$0.02467, with only two pairs left. This is sensitivity
  to one observation, not an optimized-build estimate. No upstream
  provider errors were observed; captured request counts matched all
  1,495 prompt starts. Outer tool success does not establish nested command
  success.
- **Pilot.** Four Terra feasibility attempts used $0.28716 across 181
  inference requests. Both `clap` arms passed the raw check; both `bat`
  arms missed the exact oracle and passed the normalized probe. Three
  outer errors came from two empty waits and a shell call with an
  unsupported field. The pilot is outside all matched estimates.

## Workloads and evidence

The study used frozen fixture revision
`754c0df2342e12613842b55f5b9dda4e3fc14aa4`. The [current fixture
runbook](../../../share/evals/team/README.md) links both upstream fixes.
The fixture caches pinned source and locked dependencies
outside the trial. It copies a history-free snapshot into each private
workdir with a fresh offline Cargo target. The independent oracle checks
candidate production source against a pristine archive; the candidate
suite and changed regression tests are checked separately. Fixture preparation
fetches the source code. The results archive omits it.

[Methods](methods.md) · [Per-task results](by-task.csv) ·
[Matched pairs](pairs.csv) · [Paired medians](deltas.csv) ·
[Timeout sensitivity](sensitivity.csv) · [Trials](trials.csv) ·
[Roles](roles.csv) · [Errors](errors.csv) · [Pilot](pilot.csv) ·
[Pilot roles](pilot-roles.csv) · [Pilot errors](pilot-errors.csv) · [Exclusive handoff census](handoffs.md) ·
[Checksums](SHA256SUMS)
