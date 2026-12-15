# Python prompt screens — 2026-12-15

[Methods and evidence](methods.md) · [Per-task results](by-task.md) ·
[Separate stdout pilot](stdout-pilot/README.md) ·
[Earlier interrupted screen](../2026-12-15-codemode-sustained/pilot/README.md)

The A and B screens used Tau build `d4f33f2e1cced81bc74bda9161db71c732dd14d5`
and Monty `d9aa5df`. The results include all 42 attempts in exclusive
mode: 36 in the balanced **A** screen (shorter helper guidance) and six
in the interrupted **B** screen (shorter shell guidance and examples).
Each screen used its own stock prompt **S** controls. Requests count
provider inference attempts, not UI turns. No Qwen or combined **AB** trials ran.

Nominal USD prices observed usage at the cloud accounting rates rather
than reporting the actual bill. The **first-cache sensitivity** is a
calculation: it prices the first request's cached input as fresh and
leaves later cache use, output, and all other tokens unchanged.

## A: helper guidance — all planned pairs completed

Each cell reads **stock S → variant A**. Six attempts per model and variant:
three helper and three digest. All 36 attempts were correct and strict,
with zero outer tool errors.

| Model | Strict | Mean wall (s) | Mean requests | Mean nominal USD | Mean first-cache sensitivity USD | Outer errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 6 → 6 | 17.12 → 19.38 | 5.00 → 5.33 | $0.006100 → $0.006526 | $0.006951 → $0.006931 | 0 → 0 |
| Sol | 6 → 6 | 16.35 → 20.11 | 3.50 → 4.83 | $0.014743 → $0.015695 | $0.015594 → $0.015695 | 0 → 0 |
| Astra | 6 → 6 | 15.70 → 15.16 | 4.00 → 4.00 | $0.043982 → $0.046310 | $0.047387 → $0.046310 | 0 → 0 |

Variant A cut rendered developer text by 491 UTF-8 bytes and first-request
input by 116 provider tokens in every pair. Observed mean nominal cost
rose for each model. With first-request cache hits repriced, A costs
less than S for Terra and Astra in this sample and more for Sol. Stock
had one 2,688-token first-request helper cache hit for each model. Terra
also had one stock digest hit (2,688 tokens) and one variant A digest hit
(2,560 tokens). All other A-screen first requests were uncached.

Both arms delivered the expected intermediate display and final answer in
every helper trial. Sol under A added a directory listing on all three
helper attempts (2 → 3 requests); its digest mean rose from 5.00 to 6.67
requests. In the digest runs, observed bare `apply_patch` syntax occurred
9 times on Terra, 13 on Sol and 12 on Astra. Those counts plus two
additional qualified Terra calls matched observed patch dispatch counts.
No calls failed on an unbound patch name in this screen.

## B: shell example — interrupted after one pair per model

Each cell reads **stock S → variant B**. One attempt per model and variant
ran (one of three planned pairs per model). All six lookups passed the task's
strict checks and reached all 15 overlaps; two B attempts recovered from
outer errors. B cut rendered developer text by 448 bytes and first-request
input by 103 tokens in each pair. Only Terra's stock lookup had cached
initial input (2,688 tokens).

| Model | Strict | Mean wall (s) | Mean requests | Mean nominal USD | Mean first-cache sensitivity USD | Outer errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 1 → 1 | 14.89 → 21.76 | 4.00 → 5.00 | $0.003269 → $0.007318 | $0.005822 → $0.007318 | 0 → 1 |
| Sol | 1 → 1 | 13.93 → 19.32 | 4.00 → 6.00 | $0.011761 → $0.013498 | $0.011761 → $0.013498 | 0 → 1 |
| Astra | 1 → 1 | 13.71 → 13.26 | 4.00 → 4.00 | $0.041718 → $0.040252 | $0.041718 → $0.040252 | 0 → 0 |

### Tool errors and recovery

- **Sol14, request 3:** expanding a synchronous generator of bare shell
  calls into `asyncio.gather` raised `NotImplementedError`. The snippet
  failed before any nested dispatch. An async helper and a list
  comprehension recovered the lookup.
- **Terra14, request 3:** a synchronous generator passed to `all` tried
  `isinstance(r, ToolError)` before the name had been loaded and raised
  `NameError`. No nested tool dispatched, including the patch written
  later in the snippet. The agent removed the `ToolError` check and
  completed the lookup with exit and truncation checks.

An offline reproduction located both behaviors at Monty's synchronous
generator boundary (`unsupported_frame_exit` in
`crates/monty/src/bytecode/vm/call.rs`). Eager lists worked. The `ToolError`
generator succeeded after an earlier list warmed the binding; the generator
of host calls still failed. Sol14 triggered the shared stop; trials
already underway finished. This screen predates the later generator fix
and does not establish whether to adopt either variant. Compare
post-fix results in a new cohort with its own stock controls.
