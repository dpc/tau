# Prompt screen results by model and task

[Model summary](README.md) · [Methods](methods.md) · [Trial rows](trials.csv)

Each row reads **stock S → variant**. The helper and digest rows come
from the balanced A screen (three attempts per model, task, and arm).
The lookup rows come from the interrupted B screen (one attempt per model
and arm). Fresh input, cached input, and output show mean token totals per
attempt. First input shows the mean sum of fresh and cached tokens on the
first provider request.

| Model / task | Mean wall (s) | Mean requests | Mean nominal USD | Mean first-cache sensitivity USD | Mean fresh input | Mean cached input | Mean output | First input |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra / helper | 8.91 → 11.01 | 3.67 → 3.67 | $0.003732 → $0.004401 | $0.004584 → $0.004401 | 2,574 → 3,383 | 9,243 → 8,091 | 139 → 123 | 2,948 → 2,832 |
| Terra / digest | 25.32 → 27.75 | 6.33 → 7.00 | $0.008468 → $0.008652 | $0.009319 → $0.009462 | 4,025 → 4,094 | 21,519 → 23,493 | 673 → 677 | 2,947 → 2,831 |
| Terra / lookup | 14.89 → 21.76 | 4.00 → 5.00 | $0.003269 → $0.007318 | $0.005822 → $0.007318 | 1,459 → 4,392 | 12,691 → 13,821 | 235 → 447 | 2,926 → 2,823 |
| Sol / helper | 5.54 → 7.44 | 2.00 → 3.00 | $0.006084 → $0.008658 | $0.007786 → $0.008658 | 2,240 → 3,305 | 3,776 → 5,881 | 123 → 146 | 2,948 → 2,832 |
| Sol / digest | 27.16 → 32.77 | 5.00 → 6.67 | $0.023402 → $0.022732 | $0.023402 → $0.022732 | 6,077 → 5,600 | 16,649 → 23,759 | 958 → 916 | 2,947 → 2,831 |
| Sol / lookup | 13.93 → 19.32 | 4.00 → 6.00 | $0.011761 → $0.013498 | $0.011761 → $0.013498 | 3,673 → 3,807 | 9,254 → 15,635 | 349 → 432 | 2,926 → 2,823 |
| Astra / helper | 9.81 → 8.42 | 3.00 → 3.00 | $0.025025 → $0.030527 | $0.031835 → $0.030527 | 2,263 → 3,032 | 6,810 → 5,677 | 105 → 100 | 2,948 → 2,832 |
| Astra / digest | 21.60 → 21.89 | 5.00 → 5.00 | $0.062940 → $0.062093 | $0.062940 → $0.062093 | 4,526 → 4,408 | 14,469 → 14,006 | 524 → 531 | 2,947 → 2,831 |
| Astra / lookup | 13.71 → 13.26 | 4.00 → 4.00 | $0.041718 → $0.040252 | $0.041718 → $0.040252 | 3,526 → 3,256 | 9,176 → 8,809 | 246 → 267 | 2,926 → 2,823 |