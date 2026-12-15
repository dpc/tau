# Interrupted Python prompt pilot — no adoption decision

[Sustained run](../README.md) · [Pilot methods](methods.md) ·
[Observed trial rows](trials.csv) · [Planned schedule](schedule.txt)

The pilot compared exclusive-mode prompt variants on the same frozen
revision. It stopped pending input compatibility work after 13 trials:
Astra01–04, Sol01–04, and Terra01–05. All 13 passed the pilot's strict checks.
Live trials covered stock (**S**) and variant **A** on helper and digest.
Variant B, the AB batch, Qwen, and alias trials never started. The partial screen
cannot establish behavior equivalence or justify adopting any variant.

## Observed model and task pairs

The table shows the first repetition in each case: **stock S → variant A**.
Requests count provider inference attempts. Nominal USD estimates cost from usage rather than reporting a charge.

| Model / task | Slot IDs S → A | Wall (s) | Requests | Nominal USD | First input tokens | Outer errors |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra / helper | Terra01 → Terra02 | 9.92 → 7.86 | 4 → 4 | $0.00476 → $0.00442 | 2950 → 2834 | 0 → 0 |
| Terra / digest | Terra04 → Terra03 | 19.10 → 29.45 | 5 → 8 | $0.00867 → $0.00982 | 2949 → 2833 | 0 → 0 |
| Sol / helper | Sol01 → Sol02 | 7.55 → 6.96 | 3 → 3 | $0.00878 → $0.00810 | 2950 → 2834 | 0 → 0 |
| Sol / digest | Sol04 → Sol03 | 37.34 → 40.30 | 8 → 8 | $0.02670 → $0.02751 | 2949 → 2833 | 1 → 1 |
| Astra / helper | Astra01 → Astra02 | 8.28 → 8.06 | 3 → 3 | $0.03146 → $0.03054 | 2950 → 2834 | 0 → 0 |
| Astra / digest | Astra04 → Astra03 | 23.49 → 30.50 | 5 → 6 | $0.06831 → $0.08177 | 2949 → 2833 | 0 → 1 |

Terra05 was the only unpaired attempt (helper, A): 9.70 s, four requests,
$0.00468 nominal, and zero outer errors. All 13 attempts totaled $0.3155
nominal. All seven helper probes delivered the intermediate display and the
final answer as required. On both tasks and all three cloud models, variant A
cut the first request’s rendered developer text by 491 UTF-8 bytes. The
serialized developer JSON (`dev_B`) dropped by 492 bytes, and provider input
dropped by 116 tokens.

## Request diagnostics

Astra03, Sol03, and Sol04 used a bare `await apply_patch(patch=...)` after
bare shell calls and recovered with `tools.apply_patch` on the next request.
This occurred in stock and variant A. The six digest traces showed intended
failing tests followed by passing tests. The archive retains
[sanitized requests](requests.csv) and [outer calls](calls.csv). The records do not establish the state or outcomes of all nested calls.
