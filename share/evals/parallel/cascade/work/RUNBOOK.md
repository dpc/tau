# Export cascade

Each incident covers a separate customer cohort. For each incident:

* `./lookup alert INC-ID` identifies the affected job and its last healthy comparison.
* `./lookup rollout INC-ID` identifies the live build. Ignore failed or aborted deployments.
* `./lookup destination INC-ID` identifies the settled ledger.
* `./lookup job JOB-ID` gives retry counts. Compare final counts for both jobs, not intermediate snapshots.
* `./lookup change BUILD-ID` gives the changed setting on the live build.
* `./lookup ledger LEDGER-ID` gives totals and routing notes. Loss is scheduled minus distinct committed, not attempts. If any exports were lost, follow the loss link. Otherwise follow the retry link. Stop at ORIGIN.

Write a JSON object with `incidents` (an array in traversal order) and `total_lost` (sum across cohorts). Each row must have exactly these keys:

    {"incident":"INC-123","build":"B-123","setting":"batch_size","retry_delta":7,"lost":3}

`retry_delta` is affected minus healthy. Use integers for counts. Use every source above for each incident. The lookup client accepts one query at a time per invocation.
