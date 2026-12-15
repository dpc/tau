# Results by model and task

[Run summary](README.md) · [Scoring and metric definitions](methods.md) ·
[Sanitized trial rows](trials.csv)

Read each pair as **Traditional → Exclusive**. For each model, task, and mode,
we count all three attempts, including failures. Correctness and strict
adherence count passes out of three. We average wall time, turns
(provider-prompt records), nominal USD, and tokens over those three attempts.
Tool errors count non-OK outer tool calls.

Two Exclusive Qwen streaming attempts timed out with incomplete usage. We
divide the recorded cost and token totals by all three attempts; ≥ marks a
floored lower-bound mean. Qwen's nominal cost uses a proxy price, not measured
local spend. The [matched Qwen results](README.md#matched-successful-qwen-attempts)
omit both timeout pairs and the Traditional repair failure pair.

## Terra

| Task | Correct / 3 | Strict / 3 | Mean wall (s) | Mean turns | Tool errors |
| --- | ---: | ---: | ---: | ---: | ---: |
| Repair | 3 → 3 | 3 → 3 | 17.74 → 16.71 | 5.00 → 4.67 | 0 → 0 |
| Multi-file edit | 3 → 3 | 3 → 3 | 24.44 → 23.55 | 7.00 → 6.00 | 0 → 0 |
| Independent lookup | 3 → 3 | 3 → 3 | 11.46 → 12.80 | 4.00 → 4.00 | 0 → 0 |
| Dependent pipeline | 3 → 3 | 3 → 3 | 19.73 → 19.01 | 6.00 → 4.00 | 0 → 0 |
| Incident investigation | 3 → 3 | 3 → 3 | 16.15 → 17.41 | 5.00 → 5.00 | 0 → 0 |
| Streaming | 3 → 3 | 3 → 3 | 35.20 → 39.92 | 5.00 → 5.67 | 0 → 2 |

| Task | Nominal USD | Fresh input tokens | Cached input tokens | Output tokens |
| --- | ---: | ---: | ---: | ---: |
| Repair | $0.00582 → $0.00590 | 2,846 → 3,087 | 8,371 → 12,819 | 510 → 435 |
| Multi-file edit | $0.00896 → $0.00947 | 4,674 → 4,885 | 17,174 → 18,823 | 685 → 729 |
| Independent lookup | $0.00383 → $0.00489 | 2,267 → 3,225 | 5,457 → 10,844 | 258 → 225 |
| Dependent pipeline | $0.00537 → $0.00529 | 2,638 → 2,545 | 10,192 → 11,955 | 445 → 430 |
| Incident investigation | $0.00517 → $0.00548 | 2,715 → 2,645 | 8,435 → 16,243 | 406 → 405 |
| Streaming | $0.00340 → $0.00662 | 2,263 → 4,113 | 7,635 → 16,149 | 150 → 340 |

## Sol

| Task | Correct / 3 | Strict / 3 | Mean wall (s) | Mean turns | Tool errors |
| --- | ---: | ---: | ---: | ---: | ---: |
| Repair | 3 → 3 | 3 → 3 | 22.53 → 22.97 | 7.00 → 5.67 | 0 → 2 |
| Multi-file edit | 3 → 3 | 3 → 3 | 29.21 → 39.16 | 7.00 → 7.67 | 0 → 3 |
| Independent lookup | 3 → 3 | 2 → 3 | 14.88 → 15.66 | 4.33 → 4.67 | 0 → 1 |
| Dependent pipeline | 3 → 3 | 3 → 3 | 23.13 → 28.23 | 8.00 → 6.67 | 0 → 2 |
| Incident investigation | 3 → 3 | 3 → 3 | 17.53 → 18.48 | 5.00 → 6.00 | 0 → 0 |
| Streaming | 3 → 3 | 3 → 3 | 35.54 → 38.57 | 5.00 → 6.00 | 0 → 3 |

| Task | Nominal USD | Fresh input tokens | Cached input tokens | Output tokens |
| --- | ---: | ---: | ---: | ---: |
| Repair | $0.01259 → $0.01725 | 3,132 → 4,597 | 13,522 → 16,102 | 497 → 645 |
| Multi-file edit | $0.01808 → $0.02767 | 3,869 → 6,187 | 18,346 → 30,159 | 851 → 1,228 |
| Independent lookup | $0.00892 → $0.01255 | 2,405 → 3,902 | 6,234 → 11,789 | 349 → 357 |
| Dependent pipeline | $0.01033 → $0.01576 | 2,508 → 3,997 | 14,453 → 18,953 | 387 → 587 |
| Incident investigation | $0.01009 → $0.01456 | 2,640 → 4,450 | 8,266 → 17,423 | 399 → 392 |
| Streaming | $0.00685 → $0.01180 | 2,237 → 3,278 | 7,587 → 18,435 | 162 → 340 |

## Astra

| Task | Correct / 3 | Strict / 3 | Mean wall (s) | Mean turns | Tool errors |
| --- | ---: | ---: | ---: | ---: | ---: |
| Repair | 3 → 3 | 3 → 3 | 22.77 → 24.49 | 6.67 → 5.67 | 0 → 2 |
| Multi-file edit | 3 → 3 | 3 → 3 | 27.26 → 27.82 | 7.00 → 6.00 | 0 → 3 |
| Independent lookup | 3 → 3 | 3 → 3 | 14.13 → 13.65 | 4.00 → 4.00 | 0 → 0 |
| Dependent pipeline | 3 → 3 | 3 → 3 | 26.69 → 17.43 | 7.00 → 4.00 | 0 → 0 |
| Incident investigation | 3 → 3 | 3 → 3 | 20.93 → 19.01 | 5.00 → 5.00 | 0 → 0 |
| Streaming | 3 → 3 | 3 → 3 | 35.99 → 38.67 | 5.00 → 5.00 | 0 → 0 |

| Task | Nominal USD | Fresh input tokens | Cached input tokens | Output tokens |
| --- | ---: | ---: | ---: | ---: |
| Repair | $0.04699 → $0.06403 | 3,065 → 4,478 | 12,921 → 15,998 | 433 → 545 |
| Multi-file edit | $0.06175 → $0.07628 | 3,851 → 4,902 | 16,781 → 19,002 | 606 → 737 |
| Independent lookup | $0.03037 → $0.04166 | 2,139 → 3,450 | 5,215 → 9,181 | 279 → 260 |
| Dependent pipeline | $0.04295 → $0.04601 | 2,524 → 3,500 | 11,663 → 9,364 | 452 → 357 |
| Incident investigation | $0.04262 → $0.05138 | 2,552 → 3,725 | 8,036 → 13,110 | 475 → 408 |
| Streaming | $0.02765 → $0.04556 | 2,253 → 3,714 | 7,619 → 13,202 | 164 → 264 |

## Qwen IQ6

| Task | Correct / 3 | Strict / 3 | Mean wall (s) | Mean turns | Tool errors |
| --- | ---: | ---: | ---: | ---: | ---: |
| Repair | 2 → 3 | 2 → 3 | 12.52 → 13.58 | 5.67 → 5.67 | 0 → 0 |
| Multi-file edit | 3 → 3 | 3 → 3 | 44.83 → 52.57 | 9.67 → 12.33 | 0 → 4 |
| Independent lookup | 3 → 3 | 1 → 3 | 12.83 → 9.40 | 5.67 → 4.67 | 0 → 0 |
| Dependent pipeline | 3 → 3 | 3 → 2 | 18.02 → 19.20 | 6.67 → 8.33 | 0 → 4 |
| Incident investigation | 3 → 3 | 2 → 2 | 15.54 → 17.07 | 6.67 → 7.33 | 0 → 1 |
| Streaming | 3 → 1 | 1 → 0 | 39.31 → 90.84 | 6.67 → 4.00 | 2 → 1 |

Two exclusive streaming attempts timed out. Their turn counts include
unfinished requests; 4.00 is the attempt mean, not the number of turns
needed to finish.

| Task | Nominal USD | Fresh input tokens | Cached input tokens | Output tokens |
| --- | ---: | ---: | ---: | ---: |
| Repair | $0.00074 → $0.00090 | 4,443 → 5,256 | 15,445 → 18,080 | 1,177 → 1,478 |
| Multi-file edit | $0.00296 → $0.00357 | 10,167 → 11,918 | 58,944 → 90,027 | 6,041 → 7,191 |
| Independent lookup | $0.00059 → $0.00057 | 4,000 → 4,347 | 13,835 → 12,576 | 853 → 763 |
| Dependent pipeline | $0.00075 → $0.00087 | 4,184 → 4,878 | 18,080 → 28,373 | 1,230 → 1,359 |
| Incident investigation | $0.00093 → $0.00109 | 4,947 → 5,560 | 18,976 → 25,099 | 1,614 → 1,878 |
| Streaming | $0.00114 → ≥$0.00486 | 5,151 → ≥11,444 | 22,261 → ≥18,378 | 2,127 → ≥11,441 |
