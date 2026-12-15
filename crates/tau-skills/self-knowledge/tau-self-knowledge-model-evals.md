---
name: tau-self-knowledge-model-evals
description: Use when benchmarking models, designing agent evals, comparing traditional tools with codemode, or using A/B tests for prompt minimization.
advertise: false
---

# Benchmark models and tune prompts

Pick a question you can test: can the model complete the task with the tools
it gets? Does a prompt change improve a specific behavior?
Use \`tau-self-knowledge-exec\` for the runner, forwarded providers and
accounting. See \`share/evals/README.md\` in the source checkout (or
\`$TAU_SHARE_DATA_DIR/evals/README.md\` if installed) for fixtures and commands.

## Start small and find the first failure

1. Start with **one agent**, delegation disabled, and just the tools it needs.
   Validate traditional tools first, then run the same task in strict codemode
   with the equivalent operations available inside \`exec\`. Check the
   effective role, model/effort, tool declarations and system prompt, not just
   the config you meant to use. If the traditional baseline fails unexpectedly,
   diagnose that before comparing modes.
2. Pick a tiny task with an observable result. For example, fix a wrong
   multiplier in a unit conversion, touch only the source file, and run its
   existing test. Grade the resulting file, check for unrelated edits and
   rerun the test independently. Confirm the grader rejects the starting
   fixture and accepts a known-good result. When dispatch itself is in doubt,
   use a deterministic provider to verify a real tool call and its side effect.
3. Find the first point where the run departs from the expected behavior.
   Did the model print literal tool markup instead of making a structured
   call? Did it call the wrong tool, hit a tool error or loop guard, report
   success early, or time out? Use the trace and artifact to distinguish model behavior from harness failures.
   Score task success and protocol errors separately: a correct edit and a bad
   final reply can occur in the same run.
4. Fix or isolate that failure at the same difficulty. Try a second small
   task that requires the same behavior before escalating: a one-line prefix
   check instead of the conversion, for example. Then increase difficulty
   along one dimension at a time: add steps, dependencies, ambiguity, or
   delegation. Keep an easier passing case as a control. At the next failure,
   repeat the diagnosis at that difficulty. For tool scheduling, the bundled
   \`parallel/incident\` and \`parallel/cascade\` cases go from two waves of
   lookups to repeated linked cohorts.

## Investigate tool-call errors

Investigate every tool-call error in traditional mode and codemode, including
errors the model recovered from in passing runs. For local models, investigate
at least a sample of errors with the same scrutiny.

Start by looking for a harness bug. Compare the attempted call and its result
with the tool declarations and instructions the model saw. Adapt Tau's tools
to the model's reasonable expectations.

Record what the evidence points to: a model mistake, a tool or harness
failure, or misleading guidance. If the cause is unclear, say so. Explain
any exclusion before dropping a run from the comparison.

## Improve built-in guidance, not task prompts

Focus on improving Tau's built-in prompts and tool guidance so models can
use the harness and its tools across tasks. Keep eval prompts and fixtures
stable by default. If you need a small correction to measure the intended
behavior, document the change and use the same corrected inputs in both arms.
Keep fixture-specific hints, answers, and procedures out of the built-ins.

At the first failure, compare the run trace with the request sent to the
provider, including the rendered instructions and tool declarations, and with
the tool results the model saw. Look for missing, ambiguous, or contradictory
guidance about the harness or its tools. Clarify or remove misleading text
at its source. If guidance is missing, add only enough to help models with
the same behavior across tasks.

See `tau-self-knowledge-debugging` for private provider request captures.

## Measure behavior, then minimize the prompt

- State the target and acceptance criteria first. For parallelism, measure
  whether independent calls actually overlap, dependencies stay ordered, and
  answers remain correct. A single request containing a serial shell loop is
  batching, not parallelism. Count duplicate queries separately; a better
  tool metric need not improve end-to-end latency.
- Use the stock prompt as A. In B, target the observed mistake. Try different
  approaches: a short corrective rule, a contrast with the bad behavior, or a
  general example drawn from outside the eval fixture. Once a variant works,
  try deleting the instruction as a control. Test compact rewrites against
  stock and the best longer candidate.
  Prefer the shortest **tested** version that preserves the quality and behavior you
  need on the original and transfer tasks. If none improves on stock, keep
  stock. Measure the effective prompt size; fewer characters need not mean
  fewer input tokens.
- Use fresh sessions and work trees. Pair trials on the same case, alternating
  order (AB, BA, AB, BA), and keep the task, grader, build/worker, provider
  route, effort, time budget and concurrency fixed except for what you are
  testing. For prompt tests, diff the effective prompts and tool schemas.
  Start with serial trials for uncontended timing. Record cache conditions
  and observed cached input tokens: a fresh session or unique prefix does not
  guarantee a cold provider cache. Label separate cache or configuration
  diagnostics rather than pooling them with the main comparison.
- When tuning shared guidance, test the same tasks and prompt variants on all
  target models in parallel, with serial trials within each model. If model
  lanes contend for resources, run them serially to protect scores and timing.
  Check configured grants and
  verify that the rendered tool declarations and guidance expose equivalent
  capabilities. Compare each variant with the baseline for that model. Report
  effects by model so gains on one model do not hide regressions on another.
  Note differences in provider, effort, or tools.
- For stochastic model comparisons, run at least three independent attempts
  per task per arm, including controls and shorter prompt variants. Run more
  attempts if results are noisy, and report all attempts. To test whether the
  gain transfers, reserve a task at similar difficulty that you haven't used
  to tune or select the prompt. Keep timeouts and bad model runs in the denominator. List invalid
  setup attempts separately and explain each exclusion.

## Report pass rate, cost, and wall clock

Lead with pass rate, cost, and wall-clock time for each arm and case. Give
pass counts and percentages, the units and aggregation for cost and time,
and what the timer covers. In this illustrative example, each arm counts all
attempts and wall time covers the Tau invocation:

| Arm | Pass rate (passed/attempted) | Est. USD/attempt (mean) | Wall s/attempt (mean) | Model requests/attempt (mean) |
|---|---:|---:|---:|---:|
| Stock | 3/4 (75%) | $0.030 | 6.2 | 4.0 |
| Short rewrite | 4/4 (100%) | $0.028 | 5.9 | 3.5 |

Mark unpriced cost as unavailable, nominal estimates as estimates, and
incomplete metering as incomplete. Report cost and elapsed time including
failures; compare completion latency separately on matched passes where
possible. A fast failure is not a speedup. Useful supporting metrics include
outer turns and model requests (distinct counts), cached/uncached input and
output tokens, tool calls/errors, overlap (observed/eligible pairs), and
agent count. Say whether counts include descendants. End with what the
evidence supports and what still needs testing.
