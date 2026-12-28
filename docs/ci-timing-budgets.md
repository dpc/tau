# CI timing budgets

Keep the whole SelfCI run, every job, and every step bounded. Preserve the
existing warning thresholds: they flag slow work before cancellation. Before
increasing a budget, investigate cache misses, machine load, test/build work, and
easy runtime improvements. Do not raise limits or reset history just to make CI
pass.

## Test infrastructure checks

Standard SelfCI uses explicitly selected checks for source and application/tool
behavior, not `nix flake check`. Tests of the checkers themselves are opt-in:

```sh
TAU_CI_TEST_INFRA=1 selfci check --candidate <change-id>
```

Use this only when changing test infrastructure: ast-grep rule and path-filter
tests, field/line limit checkers, package literal-include parser fixtures, or
SelfCI routing. `TAU_CI_FULL=true` does not enable these fixture/selftests.
Actual source enforcement remains unconditional.

Tau product Rust release builds are forbidden in every SelfCI lane, including
transitive builds and `TAU_CI_FULL`; see
[GATE-selfci-no-rust-release-builds](../specs/GATE-selfci-no-rust-release-builds.md).
This is a written policy, not a per-build derivation preflight. Timeout warnings
refer to these rules; investigate regressions before increasing budgets.

Diagnostic-tool, native-packaging, and Linked Specs installer tests check their
respective tools' functionality and remain in standard CI. They do not test CI
checkers. The full crates.io publication-closure checker and real-Cargo
build-identity matrix run separately during
[pre-release verification](sdk-releases.md#pre-release-verification).

## Absolute safeguards

The run still warns at **3 minutes** and fails at **6 minutes**. Configured
job and step defaults fail at **5m30s**, covering the main dispatcher, implicit
steps, new lanes, and the optional full coverage step. Explicit instance limits
in `.config/selfci/ci.sh` tighten those defaults:

| Scope | Hard limit | Evidence and margin |
| --- | --- | --- |
| lint job | 3m | 142.534s in a slower successful run; about 26% headroom |
| cargo job | 5m30s default | 240.274s with rebuilding; about 37% headroom |
| site job / step | 2m30s / 2m | 0.483–0.595s cached; retain the existing 2m job warning and allow rebuild headroom |
| Nix cargo pre-build + Nix cargo tests | 5m combined | 233.952s before the split; about 28% headroom at the time |
| treefmt step | 1m | 10.733–14.703s; preserve the 30s warning |
| other explicitly capped steps | 90s | Largest observed: metadata 40.058s, duplicate inventory 36.780s; preserve all existing warnings |

These conservative safety limits are not homogeneous benchmark percentiles.
The main dispatcher completed in 0.010–0.012s, but uses the shared job default
rather than a brittle millisecond-scale limit. Its job finishes after submission;
it does not wait for child jobs. Queue residence does not consume a job's clock.

### Reading cargo timings

- **Nix cargo pre-build** builds the workspace artifact and runs the docs and
  Clippy checks.
- **Nix cargo tests** runs the existing Nextest suites using that artifact.
  It starts only if **Nix cargo pre-build** succeeds.

The steps share the original 2m warning threshold and 5m hard limit. The
test step gets an estimate of the time left after pre-build, rounded down to
whole seconds. Its warning threshold is at least 1s, so it can warn even if
pre-build has warned. The cargo job and run limits are unchanged.

Both timings include the effects of Nix evaluation, substitution, and cache
hits. The test step can also unpack workspace artifacts, compile or link test
binaries, and set up the suites. When the test derivation runs, use the
Nextest summaries in the Nix logs to see how long the tests took. A cached
test result means no tests ran in that step. Compare step durations from runs
with comparable cache states.

SelfCI tracks each new step in a separate timing history, without carrying
over the **Nix cargo checks** baseline. The cargo job and run keep their
existing histories.

### Optional coverage

The optional `TAU_CI_FULL=true` cargo-crap step retains its 1m warning and uses
the shared 5m30s hard limit, inside the cargo and whole-run limits. There is no
representative current cold coverage measurement supporting a tighter cap.
An older serial coverage observation was 492.917s, already incompatible with
the existing 6m run cap; this rollout does not expand that cap or claim that
cold full-coverage builds fit it.

## Historical regression policy

`ci.yaml` selects p90 over the last 30 days and sets a `"+25%"` relative
warning threshold for the whole run and every job and step. No scope has a
relative failure threshold. Absolute limits still cover every scope, and existing
per-instance warnings remain in place. SelfCI also warns when a scope crosses
its baseline.

Available samples do not establish that ordinary variation stays below 25%.
Across genuine checks, cargo rose from 5.736s to 7.602s (+32.5%), lint from
64.467s to 102.092s (+58.4%), treefmt from 10.583s to 14.249s (+34.6%), and
metadata from 21.332s to 40.253s (+88.7%). Package rose from 18.484s to 22.207s
(+20.1%); historical cargo and package measurements were 240.274s and 169.635s.
Scan rose from 6.731s to 7.909s (+17.5%), but three uncontrolled local samples
do not establish reliable 25% headroom. Dispatcher timings rose from 0.009710s
to 0.012981s (+33.7%). Duration alone is not a stability criterion. Before adding
relative failures at any scope, collect representative, comparable cache, host,
mode, and load samples that show 25% exceeds ordinary variation. Whole-run
history shares the same comparability limits; waiting for ten samples cannot
make its cohorts comparable.

The optional full coverage step, its enclosing cargo job, and the run have
relative warnings; absolute hard limits still apply. Cohorts are shared across
`TAU_CI_FULL` settings. Current measurements do not establish that cold
full-coverage builds fit the limits.

The published timing implementation is SelfCI
`a3996191207190a17672ec0f60acbe134140335d`; no project SelfCI pin is required.

History is local `.config/selfci/timings.local.jsonl`, protected by
`timings.local.lock`; both are ignored. Only successful runs and successful
scope timings enter the frozen baseline, matched by scope kind, exact job/step
names, repeated-step occurrence, and executed command. Changing a script behind
the same command does not reset the cohort.

**Warmup does not gate warnings:** with zero samples, SelfCI cannot resolve a
relative threshold and warns; with 1–9 samples, it compares and can emit
warnings. The ten-sample minimum remains for any future relative failure
enforcement, but no current relative threshold fails. Absolute limits remain
active. Collect genuine checks during normal work rather than manufacturing
history or repeating full CI solely to reach ten samples.

Hosts, revisions, check versus MQ, cache state, and `TAU_CI_FULL` do not partition
cohorts. Load is diagnostic, not a timing correction. Expect rebuilds to differ
greatly from cached checks, and inspect the actual local samples before treating
a relative warning as a code regression. This policy assumes routine
checks use comparable host resources and parallelism; it is not a cold-build SLA.
When workload or execution conditions materially change, investigate first, then
use `selfci timings stale` to mark older-started runs ineligible for future
baselines without deleting diagnostic history. Document why the reset is valid.

## Calibration evidence

On November 16, 2026, historical successful core CLI summaries showed 59.408s
cached versus 240.419s with rebuilding. Those summaries measure the job execution
phase; the text logs did not record exact whole-run durations. The slower run
supplied the larger job/step values above; caches and concurrent host load were
not controlled. A fresh default check before this change passed with a 64.582s
CLI job execution summary (lint 64.467s, cargo 5.736s, package 18.484s, site
0.538s), starting from no native timing history. Native timings, including
preparation, measured 73.626s for the check and 73.705s for the run. Historical
text logs informed absolute margins only: they were not imported as baseline
samples.

At the time, the graph ran workspace build, docs, Clippy, and tests together,
with independent package work and metadata/duplicate inventory off the cargo
critical path. Package version and provenance checks have since moved out of
normal CI. See [release builds](release-builds.md).
