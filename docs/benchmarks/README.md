# Benchmark results

Compare Tau revisions or configurations using live measurements on matched
workloads. Use deterministic tests for regression coverage. The comparisons
apply to the workloads in each report.

| Date (UTC) | Run | Tau revision |
| --- | --- | --- |
| 2026-12-15 | [Traditional vs. exclusive code mode](2026-12-15-codemode-matched/README.md) | `969059a6` |
| 2026-12-15 | [Sustained code-mode comparison and interrupted pilot](2026-12-15-codemode-sustained/README.md) | `969059a6` |
| 2026-12-15 | [Sequential cloud code-mode comparison and CLI pilot](2026-12-15-codemode-sequential/README.md) | `77da2dae` |
| 2026-12-15 | [Python prompt screens and interrupted stdout pilot](2026-12-15-codemode-prompt-screens/README.md) | `d4f33f2e`, `77da2dae` |
| 2026-12-15 | [Matched Python prompt minimization](2026-12-15-codemode-prompt-minimization/README.md) | `6c5f8d09` |
| 2026-12-16 | [Historical Rust debugging teams](2026-12-16-rust-debugging-teams/README.md) | `94d837c4` |
| 2026-12-16 | [Codex-inspired same-exec handoff prompt screen](2026-12-16-codemode-same-exec/README.md) | `cb364728` |
| 2027-01-02 | [Pi vs. Tau on three Python repairs](2027-01-02-pi-vs-tau/README.md) | `4ce1e259` |

For future runs, add a dated directory and an entry in this index. Record the
exact Tau revision, model routes and effort, tool policies, tasks and scoring,
schedule, trial limits, and metric definitions. Start with side-by-side
absolute values for each model, then break them down by task. Report
correctness, strict adherence, wall time, turns, nominal cost, token counts,
and tool errors. State which attempts each count or mean covers. Include
failed attempts, list unstarted slots on their own, and flag incomplete usage
in the all-attempt results. Label any matched subset and state which pairs it
includes. Keep sanitized per-attempt rows with the summary. Note changes to
inputs, accounting, or capture that affect comparisons with older runs.

Keep raw captures, credentials, private configurations, and model transcripts
out of the repository. Include task text and fixture hashes when they are safe
to share.
