# Sustained code-mode comparison — 2026-12-15

[Original matched matrix](../2026-12-15-codemode-matched/README.md) ·
[Methods and archived data](methods.md) · [Request diagnostics](diagnostics.md) ·
[Interrupted prompt pilot](pilot/README.md)

## Results by model

Each result cell shows **traditional → exclusive**. All 36 cloud slots ran (six
per model and mode); Qwen IQ6 ran only the first four of 12 planned slots
(one pair per workload). The table includes all sessions attempted on Tau revision
`969059a67e13c2fc5005380ec51a213e2f706fce`. Each session contains one user turn with all tickets in the bundle. Requests count provider inference
attempts; errors count non-OK outer tool calls. Nominal USD estimates cost from token usage, with proxy prices for Qwen.

| Model | Full bundles | Tickets passed | Mean wall (s) | Mean requests | Mean nominal USD | Outer errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 3/6 → 3/6 | 15/18 → 15/18 | 39.56 → 45.95 | 4.00 → 6.00 | $0.01533 → $0.01800 | 0 → 0 |
| Sol | 6/6 → 6/6 | 18/18 → 18/18 | 81.47 → 109.36 | 6.50 → 8.83 | $0.05575 → $0.07468 | 0 → 7 |
| Astra | 6/6 → 5/6 | 18/18 → 17/18 | 54.55 → 48.17 | 5.00 → 4.67 | $0.14971 → $0.14336 | 0 → 0 |
| Qwen IQ6 (partial) | 2/2 → 0/2 | 6/6 → 0/6 | 179.57 → 360.04 | 16.00 → 19.00 | $0.01239 → ≥$0.01792 | 0 → 4 |

Both Qwen exclusive attempts timed out. Their recorded cost and continuation
token means are lower bounds (≥), rounded down where shown. Eight later Qwen
slots did not start. Qwen's two attempts per mode cover a smaller sample than the complete
cloud matrix.

## Results by workload

The [consumer bundle](consumer.txt) has four tickets; the
[algorithms bundle](algorithms.txt) has two. A full bundle requires a successful
invocation and a pass on every ticket. Ticket pass counts also require a
successful invocation; the independent oracle checks below can still succeed
on a timed-out attempt.

| Model / bundle | Full bundles | Tickets passed | Mean wall (s) | Mean requests | Mean nominal USD | Outer errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra / consumer | 0/3 → 0/3 | 9/12 → 9/12 | 41.84 → 49.38 | 4.33 → 7.00 | $0.01668 → $0.01898 | 0 → 0 |
| Terra / algorithms | 3/3 → 3/3 | 6/6 → 6/6 | 37.27 → 42.52 | 3.67 → 5.00 | $0.01399 → $0.01702 | 0 → 0 |
| Sol / consumer | 3/3 → 3/3 | 12/12 → 12/12 | 95.82 → 112.76 | 8.00 → 9.67 | $0.06771 → $0.08009 | 0 → 3 |
| Sol / algorithms | 3/3 → 3/3 | 6/6 → 6/6 | 67.12 → 105.97 | 5.00 → 8.00 | $0.04380 → $0.06927 | 0 → 4 |
| Astra / consumer | 3/3 → 2/3 | 12/12 → 11/12 | 59.80 → 49.53 | 6.67 → 5.00 | $0.17109 → $0.15461 | 0 → 0 |
| Astra / algorithms | 3/3 → 3/3 | 6/6 → 6/6 | 49.30 → 46.81 | 3.33 → 4.33 | $0.12832 → $0.13210 | 0 → 0 |
| Qwen IQ6 (partial) / consumer | 1/1 → 0/1 | 4/4 → 0/4 | 114.17 → 360.05 | 13.00 → 22.00 | $0.00743 → ≥$0.01580 | 0 → 3 |
| Qwen IQ6 (partial) / algorithms | 1/1 → 0/1 | 2/2 → 0/2 | 244.96 → 360.03 | 19.00 → 16.00 | $0.01735 → ≥$0.02004 | 0 → 1 |

Terra missed the flight regression on all consumer runs in both modes.
Astra missed that regression in one exclusive consumer run. Sol passed all
tickets in both modes despite outer errors in exclusive mode. The Qwen exclusive
consumer and algorithms attempts passed 3/4 and 1/2 independent ticket oracles,
respectively, but neither qualified for ticket passes after timing out. See
[per-ticket grades](grades.csv) for checks and failures.

None of the 40 attempted sustained sessions ended with changes to the content
or modes of regular files outside the allowed list. The scope check compares
final snapshots and does not record temporary writes.

## First request vs. continuations

Values are mean totals per attempted session. Output includes reasoning
where the provider reported it. Requests with missing usage contribute no
recorded tokens or cost to the lower bounds. Qwen engine-only observations
([separate CSV](supplement.csv)) include 23,640 extra output tokens in the
consumer timeout and 14,954 in the algorithms timeout. The accounting figures
exclude these tokens. Final prompt usage for both attempts is unavailable.

### First request

| Model | Fresh input | Cached input | Output | Nominal USD |
| --- | ---: | ---: | ---: | ---: |
| Terra | 1,766 → 2,654 | 0 → 448 | 99 → 64 | $0.00226 → $0.00300 |
| Sol | 1,766 → 3,102 | 0 → 0 | 72 → 48 | $0.00425 → $0.00668 |
| Astra | 1,766 → 3,102 | 0 → 0 | 69 → 88 | $0.01690 → $0.02835 |
| Qwen IQ6 (partial) | 2,692 → 3,230 | 0 → 0 | 94 → 77 | $0.00020 → $0.00022 |

### Subsequent requests combined

| Model | Fresh input | Cached input | Output | Nominal USD |
| --- | ---: | ---: | ---: | ---: |
| Terra | 3,967 → 4,260 | 9,790 → 25,616 | 1,723 → 1,892 | $0.01307 → $0.01500 |
| Sol | 7,256 → 8,361 | 28,852 → 56,534 | 3,410 → 4,563 | $0.05150 → $0.06800 |
| Astra | 5,345 → 4,576 | 17,367 → 17,928 | 2,078 → 1,781 | $0.13281 → $0.11500 |
| Qwen IQ6 (partial) | 33,700 → ≥41,391 | 322,592 → ≥376,000 | 25,570 → ≥39,151 | $0.01220 → ≥$0.01770 |

Terra and Sol had higher nominal cost on both the first request and continuations
in exclusive mode. Astra's initial cost was higher, while lower continuation
cost outweighed that difference in this sample. All three cloud routes
reported 1,335 more total input tokens (fresh plus cached) on the exclusive
first request. The [request diagnostics](diagnostics.md) split that increase
between developer text and tool declarations, and describe what the captured
requests can and cannot show.

## Wrapper calls and concrete work

| Model | Mean outer calls | Mean concrete actions | Mean provider (s) | Requests missing usage |
| --- | ---: | ---: | ---: | ---: |
| Terra | 5.67 → 5.00 | 5.67 → 8.00 | 36.39 → 40.73 | 0 → 0 |
| Sol | 9.67 → 7.83 | 9.67 → 12.33 | 75.75 → 101.25 | 0 → 0 |
| Astra | 7.67 → 3.67 | 7.67 → 12.17 | 50.32 → 44.28 | 0 → 0 |
| Qwen IQ6 (partial) | 37.00 → 22.00 | 37.00 → 26.00 | 160.41 → 303.04 | 0 → 4 |

A single outer `exec` can start multiple underlying tools. Provider time sums
measured request intervals; wall time includes the invocation until shutdown.
The call and action counts do not establish whether a tool interface or prompt
section caused the observed differences. The results apply to this fixed set of
larger single-turn bundles; they do not measure multi-turn behavior or rank
models in general.
