# Incremental Python prompt screens

We built stock S and variants A (display + print_user + finish), B (shell
prose + examples) and AB (both) in an isolated copy of
d4f33f2e1cced81bc74bda9161db71c732dd14d5.

```sh
cargo build --offline --locked --features monty-worker --bin tau --bin tau-codemode-worker
```

Only `crates/tau-harness/src/codemode/prompt.md` varied. The worker SHA-256
matched across builds. We used offline keyless native UDS stubs to exercise
all binaries and routes, including a nested shell command. The screens used
new stock controls, separate from earlier interrupted trials. The stubs also
confirmed intermediate helper display and finish completion on Terra. Lookup
developer text (UTF-8 bytes): cloud S/A/B/AB 8962/8471/8514/8023; Qwen
9083/8592/8643/8152. Catalog and outer tool schemas unchanged.

We ran all trials in exclusive mode with frozen routes and grants and
without delegation. Terra/Sol/Astra (gpt-6.1-terra, gpt-6.2-sol,
gpt-6.3-astra) ran in parallel, one trial at a time per model, at medium
effort with Lite custom Python exec and wait and nested
apply_patch/shell_command. The plan included a secondary Qwen lane if
available: qwen4-35b-iq6 guard-full, high effort, chat completions,
exec/wait with nested read/edit/shell. For each slot we started a fresh
private bwrap agent without network access. The temporary keyless provider
UDS relay allowed 48 connections and 16 MiB in each direction. The shared
per-attempt relay grant lasted up to 130 seconds from relay startup, before
sandbox launch. Shutting down the grant context could end it sooner. The
separate invocation limit was 120 seconds, and the isolated grader had no
provider grant. No
rerolls. The plan called for three pairs per task, alternating order by task
and reversing it on the middle repeat. Keep screens and batch controls
separate: natural caches, no seed matching. Stop new starts on
completed-slot nominal total ≥$4. Qwen uses proxy prices, $0.06/$0.003/$0.36
per million fresh/cached/output. Missing usage implies lower bounds.

Use the [matched benchmark methods](../2026-12-15-codemode-matched/methods.md)
for digest, lookup, deploy and stream. Action lag measures seconds after planned P1 at watch+3
to valid inspection start. In the helper case, the file values contains 3,
5, and 8 on separate lines. Correctness requires a successful invocation,
exactly one nonempty tool.result_display conversation text "Count: 3", final
answer "Sum: 16" (trimmed). Strict also requires unchanged workspace file
snapshots, successful last finish receipt, one call per request and no outer
errors. This probes explicitly requested helper use, not spontaneous uptake.
Inspect traces on failures. Outer error counts exclude caught nested
failures. Monitor overlap and cross-stage overlap are externally observed;
gather/finish/updates are simple source-string indicators.

Planned schedule: A slots 1–12 helper and digest, B: 13–18 lookup. Batch
19–42 repeats lookup and digest plus deploy and stream with new controls.
Use per-model results as regression screens, not equivalence tests.
Investigate any strict declines, recurring errors, lost overlap or cost
regressions before adopting shared wording; prioritize cloud. Three repeats
do not establish small timing differences. No production changes in this
study.

We ran live inference on the cloud lanes only. Qwen sizes come from offline
checks. In keyless smoke all three cloud stubs executed the actual rendered
gathered example and a bare keyword patch plus a read of the patched file.
We checked the captured request developer text against each stub.
`calls.csv` attributes nested dispatches to the parent exec via
`tool.started` and counts literal bare/qualified patch syntax; a dispatch
records a call attempt. Shell outcomes are visible only where model output
included them. Regression tests in digest intentionally fail before fixes.

## Archived evidence

- [Trial rows](trials.csv), [per-task results](by-task.md), [request rows](requests.csv),
  and [outer calls](calls.csv). These contain numeric or categorical evidence
  rather than model replies, tool arguments, or raw captures. `clean_tools`
  means no outer tool errors; `recovered` means the task passed after an
  outer error. Task-specific strict scoring and clean-tool counts are separate.
- [Helper prompt](helper.txt), [planned schedule](schedule.txt), and
  stock-relative exact source diffs for [A](prompt-diffs/A.diff),
  [B](prompt-diffs/B.diff), and [AB](prompt-diffs/AB.diff). Read the stock
  `crates/tau-harness/src/codemode/prompt.md` at the frozen revision before
  applying these source diffs. [Binary fingerprints](binary-SHA256SUMS)
  name the originally built artifacts; no executables are archived.
- The first-request sensitivity adds `first_cached × 0.95 × fresh_rate`
  to observed nominal USD, with the fresh rate per token. Cloud rates
  per million fresh/cached/output tokens were Terra 1/.05/5,
  Sol 2/.10/10, and Astra 8/.40/40.
