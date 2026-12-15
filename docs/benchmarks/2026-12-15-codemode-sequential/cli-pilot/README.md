# Quarantined CLI message pilot — not part of scored UI sessions

[Scored sequential run](../README.md) · [Same task text](../task.txt) ·
[Planned schedule](../schedule.txt) · [Trial rows](trials.csv)

The pilot stopped after four attempts: three traditional and one exclusive.
The driver sent follow-up tickets as one-way `tau message` deliveries instead
of UI user turns. Both Astra sessions passed final grading, but the component
write audit found that both deferred ack and flight edits until turn 4.
Treat these rows as pilot observations, separate from the scored UI comparison.
Session IDs restart in the scored cohort. Use both cohort and ID to identify
an attempt.

| Slot | Model | Mode | Full pass | Tickets passed / 4 | Wall (s) | Requests | Nominal USD |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra01 | Terra | traditional | no | 3 | 95.70 | 22 | $0.02736 |
| Sol01 | Sol | traditional | yes | 4 | 123.41 | 25 | $0.07477 |
| Astra01 | Astra | traditional | yes | 4 | 71.74 | 12 | $0.14681 |
| Astra02 | Astra | exclusive | yes | 4 | 80.36 | 12 | $0.16079 |

Recorded nominal usage was $0.40973 across these four attempts. The other
14 planned slots did not start. Nominal cost is usage-based, not a charge.

## Pilot methods

We used the same binaries as the cloud screens. We built them in debug mode
from the frozen git archive `77da2daefb6851773d9126dfed37c762b48492fb`,
which includes Monty `f457c7e1e61d9974f26690b622a18a7c001f2989`:

```sh
cargo build --offline --locked --features monty-worker --bin tau --bin tau-codemode-worker
```

- `tau`: `de15784f6f71bb202af9c959d3cdcaf8257f1c7fad985a07a11d0ac4f73b6cd9`
- `tau-codemode-worker`: `90930796cced09f275a5abf68f69bf00e443a5db87cdb26708aaaa0d86a0574e`

The pilot schedule called for three serial pairs in each cloud lane
(Terra, Sol, Astra), in order T/E, E/T, T/E. This order partially counterbalances
the modes. We used natural caches and production medium effort. Traditional
mode used standard WebSocket with `apply_patch`, `shell_command`, and `wait`.
Exclusive mode used Lite WebSocket with `exec` and `wait` and the same coding
catalog. We kept the keyless UDS grants, bwrap isolation, hidden ticket graders,
and 360 s invocation cap from the [sustained consumer bundle](../../2026-12-15-codemode-sustained/methods.md). There were no Qwen trials.
Before the live sessions, offline stubs verified a shell tool call, durable
turn settlement, and `previous_response_id` continuity through four turns
for all models in both modes. The pilot kept every attempted slot.

For each session, the driver started a new `tau serve` process and a fresh
workspace with all four component trees. It sent the first ticket through
`--bootstrap-prompt-file` (the local UI path). The driver polled the agent-performance trace for outer-turn settlement, then
sent the next ticket to the same agent with a one-way `tau message`. This
exercised ordinary context reuse. The follow-up envelopes were CLI messages
that instructed the agent not to reply. We kept the task wording fixed. The task file starts with the paragraph
repeated on each ticket, followed by the ticket texts in delivery order.
We ran the hidden graders per component after all four turns, so later edits
could affect scores. The agent received no grading feedback in context. A full
pass required session completion and all component checks. We also recorded
the independent checks separately.

Session wall time runs from controller startup through shutdown and includes
polling and trace overhead. Turn wall time comes from journal intervals, so
the sum of turn times can differ from session wall time.

Only Astra ran both modes, once each. The four pilot attempts document the
delivery issue and do not support a mode comparison. Ticket order stayed
fixed, so later turns also differ in difficulty and context length.

`delivery.csv` compares controller settlement timestamps with the first and
last inotify `close_write` events for files under each component directory,
including temporary files. Both clocks are relative to startup, with a slight
offset between monitor and controller. In both modes, Astra deferred ack and
flight edits until after turn 3 and passed all four tickets at final grading.
Follow-ups carried `cli_message` instead of user `source=ui`. Terra01's flight
regression test did not finish on the original implementation, so it did not
satisfy the assertion gate. There were no outer tool errors.

## Archived evidence

[Session rows](trials.csv) · [Turn rows](turns.csv) · [Grades](grades.csv) ·
[Flight regression checks](flight.csv) · [Delivery and write times](delivery.csv) ·
[Provider requests](requests.csv) · [Outer calls](calls.csv) ·
[Action summaries](actions.csv) · [SHA-256 hashes](SHA256SUMS)
