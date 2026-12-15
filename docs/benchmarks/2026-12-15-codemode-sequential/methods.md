# Sequential cloud coding methods — 2026-12-15

We used the same binaries as the cloud screens. We built them in debug mode
from the frozen git archive `77da2daefb6851773d9126dfed37c762b48492fb`,
which includes Monty `f457c7e1e61d9974f26690b622a18a7c001f2989`:

```sh
cargo build --offline --locked --features monty-worker --bin tau --bin tau-codemode-worker
```

- `tau`: `de15784f6f71bb202af9c959d3cdcaf8257f1c7fad985a07a11d0ac4f73b6cd9`
- `tau-codemode-worker`: `90930796cced09f275a5abf68f69bf00e443a5db87cdb26708aaaa0d86a0574e`

The schedule called for three serial pairs in each cloud lane
(Terra, Sol, Astra), in order T/E, E/T, T/E. This order partially counterbalances
the modes. We used natural caches and production medium effort. Traditional
mode used standard WebSocket with `apply_patch`, `shell_command`, and `wait`.
Exclusive mode used Lite WebSocket with `exec` and `wait` and the same coding
catalog. We kept the keyless UDS grants, bwrap isolation, hidden ticket graders,
and 360 s invocation cap from the [sustained consumer bundle](../2026-12-15-codemode-sustained/methods.md). There were no Qwen trials.
Before the live sessions, offline stubs verified a shell tool call, durable
turn settlement, and `previous_response_id` continuity through four turns
for all models in both modes. All slots count.

For each session, the driver started a new `tau serve` process and a fresh
workspace with all four component trees. It sent the first ticket through
`--bootstrap-prompt-file` (the local UI path). The driver polled the agent-performance trace for outer-turn settlement, then
entered the next ticket in a private tmux terminal running `tau attach` on the
same session. The stubs verified `source=ui` for all follow-up user turns.
`ui.csv` checks delivered tickets against captures. We kept the task wording fixed. The task file starts with the paragraph
repeated on each ticket, followed by the ticket texts in delivery order.
We ran the hidden graders per component after all four turns, so later edits
could affect scores. The agent received no grading feedback in context. A full
pass required session completion and all component checks. We also recorded
the independent checks separately.

Session wall time runs from controller startup through shutdown and includes
polling and trace overhead. Turn wall time comes from journal intervals, so
the sum of turn times can differ from session wall time.

Compare modes within this build. The earlier bundled run used a different
prompt/worker version and a different delivery schedule, so that comparison
cannot isolate the effect of sequential delivery. Ticket order stayed fixed,
so later turns also differ in difficulty and context length.

## Measurement

The [initial four-slot pilot](cli-pilot/README.md) (Astra01, Astra02, Terra01, Sol01) was quarantined, with $0.40973 nominal usage. The driver sent follow-ups as one-way CLI messages instead of UI user turns.
Both Astra sessions deferred edits on the second and third tickets until the
fourth turn, then passed all checks. All scored runs started with fresh state
and workspaces and used UI ticket delivery. IDs restart at 01 in the scored
cohort, so an ID is unique only within its cohort. Natural cross-session
provider cache effects remain, including possible effects from the pilot.
The soft stop for the scored phase was $4.59.

Nominal USD per million fresh/cached/output tokens: Terra 1/.05/5, Sol 2/.10/10, Astra 8/.40/40. We cross-checked provider accounting against token counts. The request tables
split usage by first and later provider inference requests. The cold and free
input calculations reprice only the first request's input and hold all other
tokens fixed. The turn tables use actual delivery boundaries, but ticket pass
flags reflect final grading. Whole-session means cover three runs, and ties
do not count as wins.

We count every non-OK outer call status as an outer call error and report
nonzero direct shell exits separately. We count inner dispatches from session
`tool.request` observations, which expose only some nested results. Where
the AST is unambiguous, we use it to identify the nested patch name and
argument shape. We measure JSON byte classes by reserializing to compact
UTF-8 rather than estimating from tokens.

## Invocation diagnosis

This binary predates the Monty tool-result attribute compatibility fix
(`d4f33f2e`). A bare patch dispatch means a Python AST call to the unqualified apply_patch name with an observed nested tool.request. Modified-path evidence is from visible tool output, not a reconstruction of hidden inner terminal status. Calls that fail before dispatch do not enter dispatch counts.

Sol02 request 21 (turn 4) returned unexpected EOF in exec before patch dispatch. The completed provider custom-call input exactly matched the traced argument and stock Python AST independently rejected it as an unclosed parenthesis. The source used `apply_patch(patch(` where `apply_patch(patch=` was intended; changing that character alone produces syntactically valid Python. The very next request used keyword syntax, reached the patch tool, and reported the expected modified path. The subsequent shell test succeeded and all ticket oracles passed. This is a model-generated syntax error rather than an unknown alias or evidence of harness truncation. The totals include the entire failed request.

Audit: all 72 ticket deliveries had complete ticket text and a UI envelope. All 54 followups continued via previous_response_id, and each turn made at least two outer tool calls. All 360 requests accounted, with 18 WebSocket upgrades, 342 previous_response_id continuations, and no silent reconnects. No off-scope final regular file content or mode changes. Nominal $1.94817335 for scored runs; $2.35790030 including quarantined pilot. All 50 observed nested patch dispatches were bare keyword calls, all showed modified paths. Twenty nonzero direct shell exits were failing test assertions. Full outer tool outputs showed no other recognized tool-error markers beyond the single recovered Sol02 typo; nested tool results can be hidden. Cases with zero direct apply_patch invocations can still edit files via shell.

[Flight rows](flight.csv) document the regression gate on the *original* unfixed code. All three missed flight tickets passed hidden behavior but the submitted regression against the original stopped mid-test without a unittest summary, consistent with the 10 s grader timeout; an assertion failure was required. [Delivery rows](delivery.csv) align controller settlement timestamps with inotify close_write events for files under each component directory, both relative to startup (slight offset between monitor and controller). This includes temporary files. Compare with the CLI pilot to check whether edits were deferred.

## Archived inputs and evidence

- [Task text](task.txt) and [paired schedule](schedule.txt).
- [Session rows](trials.csv), [user-turn rows](turns.csv), [final grades](grades.csv),
  [flight regression checks](flight.csv), and [UI delivery checks](ui.csv).
- [Delivery and write times](delivery.csv), [provider requests](requests.csv),
  [outer calls](calls.csv), and [underlying action summaries](actions.csv).
- [SHA-256 hashes](SHA256SUMS) for the unchanged data and inputs.
  These files contain no private wire payloads, raw tool output, or transcripts.
