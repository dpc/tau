# Traditional vs. exclusive code mode — 2026-12-15

Tau revision `969059a67e13c2fc5005380ec51a213e2f706fce` (`pxxyvkms`).
We compared the production tool routes for Terra, Sol, Astra, and Qwen IQ6,
with three attempts per model, mode, and task. We used isolated coding agents,
fixed prompts, and natural cache behavior across six tasks: a small coding
repair, a multi-file edit, independent lookups, a dependent pipeline, incident
investigation, and streaming output.

- [Methods and scoring](methods.md)
- [Offline cloud request-size diagnostic](cloud-request-size.md): why exclusive
  mode sends a larger first request with the benchmark grant and a smaller one
  with the built-in engineer grant, and how bytes differ from live token counts.
- [Sanitized trials](trials.csv) and [slot schedule](schedule.txt)
- Task prompts: [repair](tasks/repair.txt), [digest](tasks/digest.txt),
  [lookup](tasks/lookup.txt), [deploy](tasks/deploy.txt),
  [incident](tasks/incident.txt), [stream](tasks/stream.txt)
- [SHA-256 manifest](SHA256SUMS): original run-relative names for binaries,
  fixture files, and runner inputs. The archive includes the task texts and
  schedule; it omits the full fixtures and runner.

## Results by model

Read each cell as **traditional → exclusive**. Each mode ran all 18 scheduled
attempts per model, including failures and timeouts. Turns are provider-prompt
records (inference requests), not user messages. Tool errors are counts of
non-OK outer calls; a failed \`exec\` may count as one while inner failures can
go uncounted.

| Model | Correct / 18 | Strict / 18 | Mean wall (s) | Max wall (s) | Mean turns | Tool errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 18 → 18 | 18 → 18 | 20.79 → 21.57 | 38.85 → 42.03 | 5.33 → 4.89 | 0 → 2 |
| Sol | 18 → 18 | 17 → 18 | 23.80 → 27.18 | 38.74 → 41.13 | 6.06 → 6.11 | 0 → 11 |
| Astra | 18 → 18 | 18 → 18 | 24.63 → 23.51 | 36.27 → 42.92 | 5.78 → 4.94 | 0 → 5 |
| Qwen IQ6 | 17 → 16 | 12 → 13 | 23.84 → 33.78 | 49.08 → 120.02 | 6.83 → 7.06 | 2 → 10 |

### Mean cost and tokens per attempt

| Model | Nominal USD | Fresh input tokens | Cached input tokens | Output tokens |
| --- | ---: | ---: | ---: | ---: |
| Terra | $0.00542 → $0.00628 | 2,900 → 3,416 | 9,544 → 14,472 | 409 → 427 |
| Sol | $0.01114 → $0.01660 | 2,798 → 4,402 | 11,401 → 18,810 | 441 → 591 |
| Astra | $0.04205 → $0.05415 | 2,731 → 3,962 | 10,373 → 13,310 | 402 → 428 |
| Qwen IQ6 | $0.00119 → ≥$0.00197 | 5,482 → ≥7,233 | 24,590 → ≥32,088 | 2,174 → ≥4,018 |

We estimate nominal cost from provider accounting for Terra, Sol, and Astra
and use a proxy price for Qwen IQ6. These figures represent neither actual
charges nor the cost of local inference. Two Exclusive Qwen streaming
attempts timed out with incomplete provider accounting. For that mode, we
divide the recorded cost and token totals by all 18 attempts. The ≥ symbol
marks a floored lower-bound mean. Both timeouts count in the wall time, turn,
error, and correctness figures above. The other incorrect result was a
Traditional Qwen repair that failed the hidden oracle.

### Matched successful Qwen attempts

We pair attempts by task and repetition, then keep pairs with correct results
and complete usage in both modes. That leaves 15 of 18 Qwen pairs: we drop the
two streaming timeout pairs and the Traditional repair failure pair. All 18
pairs qualify for each of Terra, Sol, and Astra, so their means stay the same.
Use the all-attempt tables above to compare reliability and see the longest
wall times.

| Model | Pairs | Mean wall (s) | Mean turns | Nominal USD | Fresh input | Cached input | Output |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Qwen IQ6 | 15 | 23.23 → 23.78 | 7.07 → 7.60 | $0.00127 → $0.00139 | 5,726 → 6,357 | 26,334 → 34,579 | 2,347 → 2,515 |

## Task breakdown

See [results for each task within each model](by-task.md) for correctness,
strict adherence, mean wall time, turns, cost, tokens, and tool errors.

### Parallelism and redundant work

For each model and mode, all three lookup attempts reached the maximum of
15 overlaps among the first valid queries. In dependent pipelines, Terra and
Astra overlapped queries across depths more often and cut mean CLI service
span to under two seconds in exclusive mode. Service span covers only CLI
evidence gathering; end-to-end wall time includes the model and Tau.

| Model | Deploy: mean service span (s) | Deploy: cross-depth overlaps | Stream: overlapping inspection trials | All CLI: duplicate queries |
| --- | ---: | ---: | ---: | ---: |
| Terra | 9.48 → 1.91 | 0 → 42 | 0 → 0 | 0 → 0 |
| Sol | 12.83 → 8.34 | 14 → 14 | 0 → 0 | 6 → 0 |
| Astra | 13.71 → 1.91 | 0 → 42 | 0 → 1 | 0 → 0 |
| Qwen IQ6 | 8.51 → 8.03 | 0 → 5 | 1 → 0 | 6 → 5 |

These comparisons apply to the six fixtures. For the cloud routes, we changed
both the request framing (standard versus Lite over WebSocket) and the tool
interfaces, so the results cannot separate their effects.
