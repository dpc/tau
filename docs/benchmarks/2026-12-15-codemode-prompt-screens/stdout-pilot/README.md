# Interrupted stdout pilot — 2026-12-15

[Later prompt screens](../README.md) · [Pilot trial rows](trials.csv) ·
[Provider requests](requests.csv) · [Outer calls](calls.csv) ·
[Pilot binary fingerprints](binary-SHA256SUMS)

This pilot ran 10 of the planned attempts on `77da2daefb6851773d9126dfed37c762b48492fb`,
before the tool-result attribute fix in `d4f33f2e`. It used the same prompt
source variants, helper prompt, and planned slot order as the later screen,
but different binaries. The pilot stopped after one attempt recovered from
an error. Keep this unbalanced pilot separate from the later screen, which
reused the slot IDs.
The pilot does not establish whether to adopt either variant.

All ten attempts passed the pilot's strict checks. Observed usage totaled
$0.1979 at nominal rates. S is stock; A changes helper guidance. Requests
count attempted provider inference.

| Slot | Model / task | Variant | Wall (s) | Requests | Nominal USD | Outer errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra01 | Terra / helper | S | 6.05 | 3 | $0.003963 | 0 |
| Terra02 | Terra / helper | A | 8.48 | 4 | $0.004496 | 0 |
| Terra03 | Terra / digest | A | 20.87 | 5 | $0.009364 | 0 |
| Terra04 | Terra / digest | S | 18.93 | 5 | $0.008646 | 0 |
| Sol01 | Sol / helper | S | 9.16 | 3 | $0.008809 | 0 |
| Sol02 | Sol / helper | A | 11.25 | 3 | $0.008532 | 0 |
| Sol03 | Sol / digest | A | 30.07 | 7 | $0.022273 | 0 |
| Astra01 | Astra / helper | S | 7.34 | 3 | $0.031636 | 0 |
| Astra02 | Astra / helper | A | 7.91 | 3 | $0.030535 | 0 |
| Astra03 | Astra / digest | A | 25.76 | 6 | $0.069643 | 1 |

## Attribute error and replay check

Astra03, digest A, read `.stdout` from the returned shell result on request 1.
The shell command dispatched, but the outer `exec` returned an
`AttributeError` because the result was a dictionary. Request 2 used bracket
access and repeated the same shell command successfully. The provider response that led to the failed call took 2.290 s and used
32 output tokens; the next took 2.547 s and used 59 output tokens. The task passed, and bare keyword `apply_patch` also dispatched
successfully on requests 4 and 5.

A separate keyless, offline replay used the real client and worker and
appended to a disposable marker before the `.stdout` read. Following the
attribute error, an independent bracket read showed the write had already
occurred. Repeating the append with bracket access wrote a second copy.
Check for side effects before retrying a host call after an outer error.
Monty rejected the dictionary subclass workaround in that build. The replay called no provider.

## Pilot scope

The pilot and later screen used the [same plan](../schedule.txt), starting
one fresh isolated agent per slot, with frozen cloud grants, a 120-second
invocation limit, and isolated grading. Stock and A both had dictionary
examples for shell results. Only the older S and A binaries listed in
the pilot fingerprints ran live; no B or AB pilot attempt started.
The later [methods](../methods.md) describe the shared task definitions.
