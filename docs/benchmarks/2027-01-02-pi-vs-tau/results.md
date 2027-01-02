# Result totals

All 36 trials passed the primary grade. Across the three models, Tau
used 42 responses in traditional mode; Pi used 61. Normalized
token use in code mode was nearly the same: 137,707.05 for Pi and
137,493.95 for Tau.

Each numeric pair in the table is **Pi / Tau**. Each model row sums three trials per
harness (Replica, Itinerary, Outage); each “All models” row sums nine.
See [trial data](trials.csv) for individual tasks and [methods](README.md)
for grading and token accounting.

| Mode | Model | Passes | Grading groups passed | Responses | Wall seconds | Fresh input | Cached input | Output | Reasoning (included in output) | Normalized token use |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| traditional | gpt-6.1-terra | 3 / 3 | 15 / 15 | 17 / 11 | 118.745 / 108.490 | 11,450 / 12,144 | 34,172 / 19,027 | 5,697 / 4,866 | 207 / 360 | 41,643.60 / 37,425.35 |
| traditional | gpt-6.2-sol | 3 / 3 | 15 / 15 | 23 / 16 | 190.447 / 182.372 | 15,643 / 16,446 | 58,600 / 38,747 | 8,084 / 8,060 | 1,206 / 1,392 | 58,993.00 / 58,683.35 |
| traditional | gpt-6.3-astra | 3 / 3 | 15 / 15 | 21 / 15 | 146.392 / 148.943 | 13,621 / 13,559 | 41,952 / 34,976 | 5,107 / 5,326 | 208 / 396 | 41,253.60 / 41,937.80 |
| traditional | All models | 9 / 9 | 45 / 45 | 61 / 42 | 455.584 / 439.805 | 40,714 / 42,149 | 134,724 / 92,750 | 18,888 / 18,252 | 1,621 / 2,148 | 141,890.20 / 138,046.50 |
| code mode | gpt-6.1-terra | 3 / 3 | 15 / 15 | 11 / 11 | 106.194 / 114.453 | 13,059 / 12,677 | 19,183 / 18,659 | 5,101 / 5,638 | 250 / 261 | 39,523.15 / 41,799.95 |
| code mode | gpt-6.2-sol | 3 / 3 | 15 / 15 | 13 / 14 | 159.858 / 168.618 | 16,667 / 17,131 | 32,862 / 33,605 | 7,156 / 7,642 | 1,345 / 1,413 | 54,090.10 / 57,021.25 |
| code mode | gpt-6.3-astra | 3 / 3 | 15 / 15 | 13 / 14 | 134.225 / 134.777 | 18,812 / 12,982 | 27,836 / 28,515 | 4,778 / 4,853 | 207 / 267 | 44,093.80 / 38,672.75 |
| code mode | All models | 9 / 9 | 45 / 45 | 37 / 39 | 400.277 / 417.848 | 48,538 / 42,790 | 79,881 / 80,779 | 17,035 / 18,133 | 1,802 / 1,941 | 137,707.05 / 137,493.95 |

Each task includes one regression group. Per harness and mode, there were
15 grading groups per model (45 over all
three models). `legacy_pass` in the CSV is the secondary grade with
fail-fast disabled on the original implementation; it does not determine
the primary pass totals. The only legacy failure was Pi’s traditional
Terra Outage attempt: tests hit assertion failures on the original, but
its suite timed out without returning unittest’s failure exit code.

- Traditional Git output counts (Pi / Tau): 1 / 0 usage banners; 5 / 6 non-repository messages.
- Code mode Git output counts (Pi / Tau): 3 / 0 usage banners; 5 / 5 non-repository messages.
