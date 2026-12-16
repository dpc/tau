# Does a same-exec reminder save a model request?

**Keep the stock prompt.** All 27 cursor attempts passed with exactly two model requests each, across all prompt variants. Compared with stock, the batching rewrite (B) added seven input tokens to the first request, and batching with explicit forwarding (C) added 33. Neither improved on stock across models.

- Sol and Astra each passed all four cursor values between calls in one exec on all nine attempts per model. The task required following cursors. These runs show the models can chain calls when the task requires it; they do not measure how often that opportunity comes up in ordinary work.
- Terra used a single Python script in a shell in eight of nine attempts and consumed all cursors before the next model request. Terra chained nested tools in just one attempt, on B. Two of three stock attempts used an external thread pool; all three C attempts used serial shell-side loops. The probes are too short to infer a general latency effect.

All 18 held-out repair attempts passed. Terra ran tests in a separate exec on every attempt. Sol and Astra ran the regression against the original code, then tested the fix. With stock, Sol and Astra each paired each patch with its test in one exec. Astra kept that pattern on C, but Sol split both pairs in two of three C runs. Sol averaged 6.33 requests and 21.94 s on C, up from 5 requests and 17.19 s on stock. Astra's C runs averaged 4.33 requests instead of 5 by batching file reads in A13 and A14, not by chaining more calls. No same-exec sequence checked patch success before dispatching the test. Three attempts per cell do not establish a repeatable speedup or regression.

All 45 attempts used one outer turn each; 146 model requests cost an estimated $0.937394 in total. The records show zero outer tool errors. The trial rows flag six attempts with Git diagnostics outside a repository and twelve with expected regression failures. Only T04 had a first-request cache hit, so the observed cost for Terra C on pages does not provide a fair cold-cache comparison.

[By model](by-model.md) · [Methods and wording](methods.md) · [Trials](trials.csv) · [Requests](requests.csv) · [Hashes](frozen.sha)
