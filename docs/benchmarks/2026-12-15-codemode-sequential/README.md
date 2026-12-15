# Sequential cloud code-mode comparison — 2026-12-15

[Methods and invocation diagnosis](methods.md) · [Scored trial rows](trials.csv) ·
[Separate CLI message pilot](cli-pilot/README.md) ·
[Earlier sustained bundles](../2026-12-15-codemode-sustained/README.md)

## Results by model

Read each pair as **traditional → exclusive**. The comparison covers
18 scored UI sessions, three per model and mode. In each session, the driver
delivered four maintenance tickets as separate user turns in the same context.
The four CLI pilot attempts are separate from these scores.
The frozen build was `77da2daefb6851773d9126dfed37c762b48492fb`, **before** the later Monty
tool-result attribute compatibility fix (`d4f33f2e`). There were no Qwen trials.

| Model | Full sessions / 3 | Tickets passed / 12 | Mean wall (s) | Mean requests | Mean outer calls | Mean nominal USD | Outer errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 1 → 3 | 10 → 12 | 88.46 → 102.25 | 20.67 → 21.00 | 16.67 → 17.00 | 0.02791 → 0.03327 | 0 → 0 |
| Sol | 3 → 3 | 12 → 12 | 130.85 → 122.36 | 24.67 → 21.33 | 20.67 → 17.33 | 0.08130 → 0.08117 | 0 → 1 |
| Astra | 3 → 2 | 12 → 11 | 89.98 → 90.13 | 16.00 → 16.33 | 12.00 → 12.33 | 0.20130 → 0.22443 | 0 → 0 |

Counts include all scored sessions. Each session had exactly four user turns;
requests count provider inference attempts. Each mode had 12 tickets per model.
To pass a ticket, the session had to succeed and the ticket had to pass its
final oracle. Nominal USD estimates cost from provider usage, not billing.
All scored requests had usage accounting.

Exclusive Terra passed two more flight tickets but took longer and cost
more on average. Sol passed every ticket in both modes; mean wall time fell
and nominal cost was nearly unchanged. Astra's mean wall time was nearly
unchanged, while nominal cost rose and one exclusive flight ticket missed
the regression check. Each model had only three paired repetitions, so these estimates are imprecise.

## Results by ticket and user turn

The turn means use measured user-turn boundaries. Each session followed the
same order: digest, ack, flight, then roundtrip. Pass counts use the final
grades, which can reflect edits from later turns. [Delivery rows](delivery.csv)
show at least one write in each scored ticket's component before its turn
settled. The rows include temporary files, so a write does not establish
correctness.

| Model | Turn | Wall s | Requests | Pass (of 3) | Fresh | Cached | Output | USD | Cumulative USD |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Terra | digest | 20.5 → 28.6 | 6.0 → 7.0 | 3 → 3 | 3833 → 5099 | 14204 → 23681 | 601 → 706 | 0.00755 → 0.00981 (+30.0%) | 0.00755 → 0.00981 (+30.0%) |
| Terra | ack | 17.6 → 20.0 | 4.7 → 5.3 | 3 → 3 | 1564 → 1958 | 20592 → 30903 | 523 → 609 | 0.00521 → 0.00655 (+25.7%) | 0.01276 → 0.01636 (+28.2%) |
| Terra | flight | 32.1 → 35.2 | 6.0 → 5.0 | 1 → 3 | 2553 → 2976 | 38973 → 40255 | 1127 → 1276 | 0.01014 → 0.01137 (+12.2%) | 0.02290 → 0.02773 (+21.1%) |
| Terra | roundtrip | 14.9 → 15.0 | 4.0 → 3.7 | 3 → 3 | 1260 → 1186 | 33416 → 37974 | 417 → 492 | 0.00502 → 0.00554 (+10.5%) | 0.02791 → 0.03327 (+19.2%) |
| Sol | digest | 28.9 → 30.6 | 7.0 → 6.7 | 3 → 3 | 4427 → 5713 | 18567 → 24031 | 853 → 867 | 0.01924 → 0.02250 (+16.9%) | 0.01924 → 0.02250 (+16.9%) |
| Sol | ack | 21.8 → 22.3 | 6.0 → 5.3 | 3 → 3 | 2376 → 2225 | 32134 → 34561 | 625 → 633 | 0.01422 → 0.01423 (+0.1%) | 0.03346 → 0.03673 (+9.8%) |
| Sol | flight | 57.7 → 48.9 | 7.0 → 5.3 | 3 → 3 | 3903 → 3750 | 60213 → 49525 | 2079 → 1960 | 0.03461 → 0.03205 (-7.4%) | 0.06807 → 0.06878 (+1.0%) |
| Sol | roundtrip | 18.9 → 17.1 | 4.7 → 4.0 | 3 → 3 | 1395 → 1278 | 52498 → 48243 | 519 → 501 | 0.01323 → 0.01239 (-6.3%) | 0.08130 → 0.08117 (-0.2%) |
| Astra | digest | 19.0 → 17.7 | 4.3 → 4.0 | 3 → 3 | 3683 → 4511 | 8500 → 10856 | 457 → 460 | 0.05113 → 0.05881 (+15.0%) | 0.05113 → 0.05881 (+15.0%) |
| Astra | ack | 19.1 → 20.1 | 4.0 → 4.0 | 3 → 3 | 1452 → 2067 | 16483 → 20351 | 533 → 609 | 0.03954 → 0.04902 (+24.0%) | 0.09067 → 0.10783 (+18.9%) |
| Astra | flight | 35.8 → 33.9 | 4.7 → 4.7 | 3 → 2 | 2503 → 2451 | 27700 → 34341 | 1205 → 1136 | 0.07931 → 0.07880 (-0.7%) | 0.16998 → 0.18663 (+9.8%) |
| Astra | roundtrip | 12.7 → 15.0 | 3.0 → 3.7 | 3 → 3 | 1144 → 1134 | 23658 → 34105 | 318 → 377 | 0.03132 → 0.03780 (+20.7%) | 0.20130 → 0.22443 (+11.5%) |

All 18 flight implementations passed hidden behavior. The three missed
tickets (Terra01, Terra05, Astra06) also passed their submitted regression
tests on the fix. Against the original implementation, those tests stopped
mid-test without a unittest summary, consistent with the 10 s grader timeout.
The task requires an assertion failure on the original; these are
regression-gate misses, not demonstrated implementation failures. See
[flight regression checks](flight.csv).

## First inference request vs. continuations

The table reports session means for the first provider inference request and
all later requests combined. Output includes reasoning tokens without a
separate charge. All first-request input was fresh in this sample: 1,642
tokens traditional versus 2,975 exclusive per cloud model.

| Model | First fresh | First cached | Later fresh | Later cached | First out | Later out | Reasoning (incl.) | First USD | Later USD |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Terra | 1642 → 2975 | 0 → 0 | 7568 → 8244 | 107185 → 132814 | 50 → 43 | 2618 → 3040 | 124 → 159 | 0.00189 → 0.00319 (+68.5%) | 0.02602 → 0.03008 (+15.6%) |
| Sol | 1642 → 2975 | 0 → 0 | 10459 → 9991 | 163411 → 156361 | 40 → 42 | 4036 → 3918 | 833 → 744 | 0.00368 → 0.00637 (+73.0%) | 0.07762 → 0.07480 (-3.6%) |
| Astra | 1642 → 2975 | 0 → 0 | 7139 → 7188 | 76341 → 99653 | 36 → 58 | 2477 → 2524 | 101 → 90 | 0.01458 → 0.02611 (+79.1%) | 0.18673 → 0.19832 (+6.2%) |

### Nominal cost sensitivity

The deltas below are exclusive minus traditional in USD per session. The
last two columns are relative cost changes after repricing only the first
input as cold or free, respectively, while holding all other tokens fixed.
These calculations show how pricing assumptions change the measured costs;
they do not forecast costs.

| Model | Δ first input | Δ later fresh | Δ later cached | Δ all output | Δ total | Cold first input | Free first input |
|---|---:|---:|---:|---:|---:|---:|---:|
| Terra | +0.001333 | +0.000676 | +0.001281 | +0.002070 | +0.005360 | +19.2% | +15.3% |
| Sol | +0.002666 | -0.000936 | -0.000705 | -0.001153 | -0.000128 | -0.2% | -3.6% |
| Astra | +0.010664 | +0.000392 | +0.009325 | +0.002747 | +0.023127 | +11.5% | +6.6% |

### Paired comparisons

For USD, wall time, and requests, count a win when exclusive had a lower
value than traditional in the same pair (out of three). Total USD includes both modes for the model.

| Model | Exclusive wins USD | Wall | Requests | Median USD | Median wall | Total USD |
|---|---:|---:|---:|---:|---:|---:|
| Terra | 0 | 0 | 1 | 0.02731 → 0.03452 | 91.5 → 110.1 | 0.1835 |
| Sol | 1 | 1 | 2 | 0.08124 → 0.08469 | 130.7 → 131.3 | 0.4874 |
| Astra | 1 | 2 | 1 | 0.19877 → 0.22416 | 93.2 → 92.8 | 1.2772 |

## Tool actions and errors

Concrete actions count underlying tool starts, whether direct or dispatched
inside `exec`. The outer `exec` call does not count as a concrete action. One
shell call can perform multiple operations. Initial fraction is the share of mean nominal cost for
first-request input alone.

| Model | Concrete actions | Shell | Patch/Edit | Read | Provider s* | Missing | Initial input USD | Initial fraction |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| Terra | 16.7 → 17.0 | 10.3 → 12.7 | 6.3 → 4.3 | 0.0 → 0.0 | 68.2 → 81.6 | 0 → 0 | 0.001642 → 0.002975 | 5.9 → 8.9% |
| Sol | 20.7 → 17.0 | 12.0 → 12.3 | 8.7 → 4.7 | 0.0 → 0.0 | 106.4 → 101.3 | 0 → 0 | 0.003284 → 0.005950 | 4.0 → 7.3% |
| Astra | 12.0 → 20.0 | 12.0 → 12.3 | 0.0 → 7.7 | 0.0 → 0.0 | 74.4 → 74.2 | 0 → 0 | 0.013136 → 0.023800 | 6.5 → 10.6% |

\* Provider seconds sum the measured request intervals.

| Model | Independent oracles | Failures (including regression) | Outer errors |
|---|---:|---|---|
| Terra traditional | 10 of 12 | flight:regression ×2 | — |
| Terra exclusive | 12 of 12 | — | — |
| Sol traditional | 12 of 12 | — | — |
| Sol exclusive | 12 of 12 | — | SyntaxError ×1 |
| Astra traditional | 12 of 12 | — | — |
| Astra exclusive | 11 of 12 | flight:regression ×1 | — |

| Model | Mode | Error requests | Output in error requests | Of all output | Output USD attached to errors |
|---|---|---:|---:|---:|---:|
| Sol | exclusive | 1 | 263 | 2.2% | 0.002630 |

The error row counts all output in the response with the Sol02 syntax error,
which the session recovered from. The cost covers that whole response's
output; it is not an estimate of avoidable cost.

| Model | Exclusive bare patch dispatches | Modified paths visible | Unknown | Direct patch dispatches |
|---|---:|---:|---:|---:|
| Terra | 13 | 13 | 0 | 19 |
| Sol | 14 | 14 | 0 | 26 |
| Astra | 23 | 23 | 0 | 0 |

There were no off-scope regular-file content or mode changes in the final
workspace snapshots. This result does not test the later attribute fix or
isolate the effect of sequential delivery from the build changes since the
earlier sustained comparison.
