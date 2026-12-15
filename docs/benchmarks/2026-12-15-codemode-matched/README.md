# Traditional vs. exclusive code mode — 2026-12-15

Tau revision `969059a67e13c2fc5005380ec51a213e2f706fce` (`pxxyvkms`).
We compared the production tool routes for Terra, Sol, Astra, and Qwen IQ6,
with three repetitions per model, mode, and task. The six tasks
covered a small coding repair, a multi-file edit, independent lookups, dependent
pipelines, incident investigation, and streaming output. The run used isolated
coding agents, natural cache behavior, and fixed prompts.

- [Methods and scoring](methods.md)
- [Sanitized trials](trials.csv) and [slot schedule](schedule.txt)
- Task prompts: [repair](tasks/repair.txt), [digest](tasks/digest.txt),
  [lookup](tasks/lookup.txt), [deploy](tasks/deploy.txt),
  [incident](tasks/incident.txt), [stream](tasks/stream.txt)
- [SHA-256 manifest](SHA256SUMS): original run-relative names for binaries,
  fixture files, and runner inputs. The archive includes the task texts and
  schedule; it omits the full fixtures and runner.

## All attempts

All 144 slots ran: 18 per model and mode. Traditional mode scored **71/72
correct and 65/72 strict**; exclusive mode scored **70/72 correct and 67/72
strict**. Mean wall time across all attempts was 23.27 s traditional and 26.51 s
exclusive.

| Model | Mode | Correct / 18 | Strict / 18 | Median / max wall (s) | Outer tool errors |
| --- | --- | ---: | ---: | ---: | ---: |
| Terra | Traditional | 18 | 18 | 18.44 / 38.85 | 0 |
| Terra | Exclusive | 18 | 18 | 18.32 / 42.03 | 2 |
| Sol | Traditional | 18 | 17 | 21.82 / 38.74 | 0 |
| Sol | Exclusive | 18 | 18 | 24.46 / 41.13 | 11 |
| Astra | Traditional | 18 | 18 | 23.76 / 36.27 | 0 |
| Astra | Exclusive | 18 | 18 | 20.76 / 42.92 | 5 |
| Qwen IQ6 | Traditional | 17 | 12 | 16.09 / 49.08 | 2 |
| Qwen IQ6 | Exclusive | 16 | 13 | 17.59 / 120.02 | 10 |

All three incorrect trials were Qwen: one traditional repair failed the
hidden oracle; two exclusive stream attempts reached the 120 s timeout.
The timeouts count in the table above. Their token and cost totals in the
CSV are incomplete. Exclusive mode recorded 28 outer tool errors versus 2 in traditional mode.
The trace can count a failed `exec` without counting every inner failure, so
these counts do not give a per-command error rate.

## Matched comparisons

We matched trials by model, task, and repetition. The table includes the 69
pairs in which both modes passed the correctness check and had complete
accounting. We calculated the percentage change from traditional to exclusive
for each pair, then took the median. For requests, we took the median of the
within-pair differences in provider-prompt records. These comparisons apply
only to successful pairs. Use the all-attempt results to assess reliability
within this run.

| Model | Pairs | Wall | Fresh input | Output | Requests | Nominal cost |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 18 | +3.9% | +30.3% | −2.0% | 0 | +12.1% |
| Sol | 18 | +6.8% | +59.9% | +42.0% | +1 | +46.2% |
| Astra | 18 | −4.8% | +44.9% | +4.0% | 0 | +27.5% |
| Qwen IQ6 | 15 | +0.5% | +12.0% | +6.7% | 0 | +11.1% |

Pooled across those pairs, the mean wall time was 23.11 → 24.02 s;
fresh input was 3,444 → 4,455 tokens; output was 837 → 924 tokens;
provider-prompt records were 6.01 → 5.81. The per-model cost changes are
accounting estimates for cloud routes and use a proxy price for Qwen; they
do not measure billed or marginal cost.

## Observations

- **Dependent pipelines:** Exclusive mode overlapped more queries at different
  pipeline depths: 103 cross-depth pairs versus 14 in traditional mode across
  the 12 deploy trials per mode. Terra and Astra cut median service span from
  9.64 s and 10.76 s to about 1.91 s each. Sol and Qwen saw no comparable
  change. Service span covers evidence gathering only.
- **Independent lookups:** Every attempt reached all 15 possible overlaps
  among the first valid queries. The CLI tasks logged 12 duplicate queries
  in traditional versus 5 in exclusive.
- **Streaming:** Inspection overlapped the watch once in each mode (traditional
  Qwen and exclusive Astra). The two Qwen exclusive timeouts are part of the
  latency and correctness results; we kept the stream task in the benchmark.
- **Scope:** The results show how the production modes differed on these six
  fixtures without establishing an overall winner. The cloud routes differed
  in both request framing (standard versus Lite over WebSocket) and tool
  interfaces, so the comparison does not isolate Python execution or prompt
  wording.
