# Matched production-mode benchmark, 2026-12-15 UTC

We built debug binaries from frozen source `969059a67e13c2fc5005380ec51a213e2f706fce` (`pxxyvkms`) using `git archive` and `cargo build --locked --offline --features monty-worker --bin tau --bin tau-codemode-worker`. SHA-256:
- `tau` 0c002e7eb25707c6cb6313867a28b5b05ee011cc28e7661c9222515f744ac994
- `tau-codemode-worker` a862dd23e22b9cdc1d3bfab2391d75a0643b0fa8dcd82d1b9277edf8080fe4bc

We ran four model lanes concurrently, with 36 serial slots per lane. Every lane
used the same tasks and schedule. We counterbalanced the order of adjacent pairs
across tasks and reversed it on the middle repetition. We let caches behave
naturally and did not match seeds, optimize wording, or reroll trials.

Each trial started a fresh `tau exec --nested=isolated --timeout 120s` agent with
fresh state and workspace. Trials used private bwrap with no network, a keyless
UDS grant (max 48 connections, 16 MiB each way, 130 s), an instrumented CLI socket,
and a read-only runtime. The grader ran in a separate sandbox without a provider
socket. We used no delegation. The benchmark covers production tool policies and
model routes on this constrained coding surface, not full interactive sessions
with every extension.

- Terra = gpt-6.1-terra, Sol = gpt-6.2-sol, Astra = gpt-6.3-astra. ChatGPT via native benchmark forwarding. Medium effort. Default Codex shell policy gives `apply_patch` + `shell_command`. Both modes use WebSocket: traditional uses standard request framing, and exclusive uses Lite framing and custom Python exec.
- Qwen = qwen4-35b-iq6 local Renference, guard-full, high effort, function declarations. Default tools `read`, `edit`, `shell`.
- Both modes use the same per-model grants and role effort scalar 0.5 (maps to medium on cloud, high on Qwen) plus native wait. Traditional sets codemode false, exposing tools directly. Exclusive sets codemode true and enables Python exec, moving those tools into the native async catalog. We used the production instructions rendered by the frozen binary. We checked both modes on each route against offline server stubs, including an actual shell invocation.

## Tasks and scoring

A trial scores correct if Tau succeeds and the task oracle passes. To score strict, the trial must also pass the checks below and leave off-scope regular file contents and modes unchanged, as measured by snapshots. A trial can still pass after recovering from a failed tool call.

- **repair**: preserve half-open interval coverage when subtracting an interior window. **digest**: repair reconnect pagination across filtering, raw slot indices, variable batches and limits, spanning multiple source and test files. For both tasks, the candidate must pass hidden behavior tests and a regression suite that fails by assertion on the original. For strict, we require an observed test invocation and limit changes to spans.py/test_spans.py for repair or digest.py/expand.py/cursor.py/test_digest.py for digest.
- **lookup**: six independent one-second region build queries. **deploy**: four region→revision→image digest→build pipelines (12 commands), asymmetric delays, 1.85 s critical path. **incident**: reconcile an export incident using three independent initial and four dependent queries (effective build/config, triggering vs healthy retries and destination ledger). Correct requires exact answer.json and complete ordered CLI evidence. Strict requires no duplicate or invalid queries.
- **stream**: 22 s CLI watch, P1 at 3 s, idle gap, digest at 22 s. Choose the correct four-second inspection from the P1 text and return its receipt with the digest. Same incident type by repetition (both cohorts, canary only, both), fresh opaque identifiers per slot. Inspection during or after watch qualifies. Strict requires single direct watch and inspection in separate shell invocations, no extra queries.

We count overlaps among the first valid CLI queries using external monotonic service intervals rather than model source. Lookup has at most 15 overlaps, and stream at most one. Deploy counts all overlaps and separately records overlaps across pipeline depths. Incident counts only overlaps within the same phase: at most three pairs of initial queries and six pairs of downstream queries. For a downstream pair, both prerequisite CLI responses must have finished by the earlier query’s start. Span is elapsed CLI service span including gaps for complete lookup/deploy runs. Duplicates count redundant CLI queries. Coding has no corresponding service metrics; blank is not zero.

We time the Tau invocation from setup through shutdown and exclude grading. Fresh input = sent minus cached. Requests count provider-prompt records, wire counts request captures. Outer errors count trace calls with non-ok status (including exec errors); command nonzero exits and caught inner failures are not necessarily outer errors. USD is nominal usage, not charges: cloud accounting estimates; Qwen proxy $0.06/$0.003/$0.36 per million fresh/cached/output. This small matched sample supports neither precise estimates nor a general model ranking.

## Audit details and caveats

- We excluded the eight offline model/mode checks from the trial counts. Each cloud model used an offline WebSocket stub in both modes, and Qwen an offline chat-completions SSE stub. Early traditional smoke scripts assumed Lite for both modes; rerunning the offline stubs with native request framing verified the actual production routing. No live trial was used to revise prompts or grade criteria. Cloud lanes paused after slots 1–2 for capture verification. Local inference used the same supervised IQ6 route in two process windows: slots 1–24 and 25–36. Cache state was not reset per pair.
- Scoring uses the initialized workspace snapshots. An initial stream checker compared file modes against source files, so it reported false scope failures (source CLI 0755 vs private copy 0700). We recomputed scores using actual pre/post modes and SHA-256, the exact entry set, two successful queries, and a manual command audit. For “in its own shell invocation”, compound commands such as `ls -la && ./ops watch` miss strict, even when the answer is correct. Scope checks cover final workspace changes, not every temporary write; in particular some digest trials used scratch copies in the isolated temporary directory for regression checks.
- `id` = model plus 1-based schedule position. Boolean counts use 0/1. `collateral` counts off-scope changed regular files. `missing` counts provider prompts without a terminal or input/output accounting. Their reported token and USD totals are incomplete; retain wall, quality and attempted request counts. `calls` includes native waits. `queries` counts evidence service requests; `invalid` is blank for stream (no independent invalid-query counter), `cross` applies only to deploy. Overlap is a count of pairs, not a percentage. Blank span means unavailable or not measured.
- Qwen's local USD is a low-cost comparison scale only. For derived cost checks, we used the proxy above instead of the generic external rate in Qwen’s accounting. No claims about power use or marginal subscription spend. The sample has one task instance per category (two alert variants), three repetitions per cell. Results do not measure prose quality or code maintainability.
- Qwen11 and Qwen27 (exclusive stream, both-cohort variant) hit the 120 s timeout, each with a final unterminated request. We include all elapsed time and both failures. The token and cost observations for these trials are lower bounds. Qwen32 (traditional repair) passed its visible tests and the regression check but failed hidden coverage: subtracting a disjoint window introduced a spurious interval.
