# Python prompt minimization — 2026-12-15

**Recommendation: adopt AC to shrink the code-mode prompt.** The study does not establish cost savings. AC combines shorter display and reply-helper guidance (A) with a single shell example that labels each result with its command (C). It cut the rendered developer text from 8,962 to 8,056 bytes and removed 206 tokens from the first request in every matched AC pair. All 180 cloud attempts were correct; 177 met the task-specific strict criteria and 173 made no outer tool errors. The study accounted for usage on all 806 inference requests. Total nominal cost was $3.836848.

## Main comparison by model

The main batch ran 12 attempts per model and arm: three each for lookup, deploy, digest, and stream. All 72 were correct and met the strict criteria. Times, turns, requests, and costs are means per attempt; outer errors are counts. `S → AC` compares stock with the combined edit.

| Model | Wall time, s | UI turns | Inference requests | Outer errors | Observed USD | First-cache sensitivity, USD |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Terra | 25.23 → 23.43 | 1 → 1 | 4.92 → 5.00 | 3 → 2 | 0.005535 → 0.006243 | 0.007025 → 0.006628 |
| Sol | 23.35 → 23.34 | 1 → 1 | 4.75 → 4.83 | 0 → 0 | 0.014890 → 0.014077 | 0.014890 → 0.014077 |
| Astra | 21.32 → 21.40 | 1 → 1 | 4.42 → 4.33 | 0 → 0 | 0.044205 → 0.046386 | 0.049312 → 0.046386 |

Batch cost rose 3.2% at observed cache rates ($0.775558 → $0.800467). Repricing **only cached input on the first request** at the fresh rate yields a 5.8% reduction ($0.854719 → $0.805088). First-request cache hits (stock → AC): Terra 7 → 2, Sol 0 → 0, Astra 3 → 0. This calculation isolates one accounting difference. It does not predict billing or cache behavior. With three pairs per task, natural caches, and pauses to diagnose failures, the study supports limited conclusions about time and cost.

## What changed the recommendation

- **Helper screen (A):** All 18 probes that explicitly requested the helpers delivered both interim and final text. All 36 attempts met the strict criteria, including the digest attempts. One digest attempt recovered from malformed Python before any nested dispatch.
- **Shell screens (B and C):** Astra repeated six lookups after receiving unlabeled output in one B attempt. Fresh B-confirm pairs reproduced the pattern once on stock and once on B. In the C screen, both C and its fresh stock controls completed every lookup with six reads and all 15 possible overlaps. The screen did not compare C directly with B.
- **Main batch (AC):** Five Terra stream attempts across both arms sent a one-second wait, outside the then-advertised two-second minimum. The harness rejected all five waits before dispatch. All five attempts succeeded on retry. The compatibility fix in `552145` postdates the cohort; these numbers do not estimate retry rates, timing, or costs with that fix.
- **Deploy confirmation (AC-confirm):** One Terra AC attempt in the batch ran queries stage by stage. Fresh deploy-only pairs were all strict and clean (18/18). All nine AC attempts achieved 14 cross-stage overlaps; of the nine stock attempts, six had 14, one had 13, and two had zero. The evidence reports this confirmation separately with its own stock controls.

## Evidence

[All phases by model](evidence/by-model.md) · [All phases by task](evidence/by-task.md) · [Run notes and diagnostics](evidence/README.md) · [Methods](evidence/methods.md) · [Manifest and metric definitions](evidence/manifest.md) · [Shared workload scoring and wall-time measurement](../2026-12-15-codemode-matched/methods.md)

The [sanitized evidence](evidence/) preserves the measured templates, [exact AC patch](evidence/AC.patch), workload prompts, binary fingerprints, and trial, request, and call rows. The study ran on Tau `6c5f8d09` with Monty `aa66b37e`, after generator suspension was fixed. Each phase used its own stock control. AB and Qwen had offline checks only; the [earlier interrupted screen and stdout pilot](../2026-12-15-codemode-prompt-screens/README.md) ran on different builds.
