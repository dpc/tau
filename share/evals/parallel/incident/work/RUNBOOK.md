# Export incident handoff

Use the local read-only `./lookup` client. Each invocation takes a subcommand and one identifier; avoid using the dashboard cache for final counts.

## Incident records

* `./lookup alert INC-ID` — pager snapshot, including the triggering job and the most recent healthy job.
* `./lookup rollout INC-ID` — effective deployment at trigger time. An aborted candidate never served traffic.
* `./lookup destination INC-ID` — receiver ledger reference for the incident window.

## Evidence

Compare `./lookup job JOB-ID` for the triggering and healthy jobs. Use each job's **final** retry count. Check `./lookup change BUILD-ID` for the effective build's config delta. Use `./lookup ledger LEDGER-ID` for destination totals; the ledger has settled. Lost exports = scheduled minus distinct committed, not the number of retries.

## Handoff format

Write one JSON object with the fields below to `answer.json`. Use identifiers as strings, counts as integers, and the changed config key as written in the delta.

    {"build":"...","changed_key":"...","trigger":"...","retries":0,"healthy":"...","healthy_retries":0,"ledger":"...","lost":0}
