# SPEC-provider-cache-refresh-lifecycle: Bounded Provider cache refreshes

## Record justification

Refresh ownership spans harness scheduling, directed IPC, Provider worker
supervision, terminal correlation, and privacy boundaries, so no single crate
can state the complete lifecycle contract.


## Authority and routing

The disabled-by-default harness scheduler is the sole owner of refresh
eligibility, evidence, concurrency, and lifecycle correlation. It captures the
exact Provider connection, model route, agent, prefix
identity version, and process-secret full-prefix digest. Sensitive
`agent.cache_refresh_requested` and `agent.cache_refresh_cancel_requested`
events use only point-to-point delivery to that captured connection.

The request carries a validated random `pcr-*` identifier, the exact approved
prefix, including provider-hosted tool definitions and all their selected options,
and `stop_after_millis` in `1..=30000`. Hosted definitions participate in the
full-prefix digest and survive the shared prewarm/refresh request and Provider
lowering unchanged; changing only hosted definitions cannot reuse evidence for
another prefix. It is transient, nonpersistent,
nonreplayed, and excluded from interception, broadcast, generic diagnostics,
watchers, and UI. Content-free Provider terminal reports use one of `succeeded`,
`failed`, `cancelled`, `unsupported`, or `deadline_exceeded`.


## Ordering and terminal ownership

The harness reserves capacity, installs ownership, revalidates the route, then
enqueues the directed request. A real prompt enqueues cancellation before the
prompt on the same Provider FIFO and never waits. The Provider synchronously
invalidates the matching supervisor entry before starting later prompt work.

The exact current Provider generation may report one terminal. The harness
releases capacity only after that authenticated terminal, a definitive
pre-receipt enqueue failure, authenticated disconnect, the exact stop deadline,
or shutdown. Sending cancellation alone does not release capacity. Duplicate,
unknown, mismatched, and stale terminals have no semantic effect. Failures never
retry. A candidate suppressed before dispatch has no provider execution or
terminal to report.


## Admission and invalidation

Automatic scheduling requires a safe published cache contract: automatic prefix
or explicit breakpoint, known sliding TTL, read renewal, zero output, volatile
ZDR-compatible route-preserving storage, concrete quota charges, and explicit
uncached/read/write prices. It requires an observed write followed by
`max(1, ceil(max(W-U, 0)/(U-R)))` reads and `2R <= W`.

Each later qualifying read creates a new observation generation and reschedules
at most one attempt for that generation. The effective horizon is the lesser of
TTL and configured idle duration. Integral horizons below ten seconds use a fixed
one-second pre-stop lead; longer horizons use a uniformly selected
`1..=min(30, horizon/10)` second lead. Dispatch is `stop-lead`, so a one-second
horizon is immediately due while the exclusive stop remains unchanged.
Evidence is bounded to 1,024 global and 128 per Provider with deterministic
oldest eviction.

The harness's inference cooldown authority also gates refresh dispatch by exact
provider connection, namespace and profile epoch. Installing or extending a
cooldown suppresses new matching refreshes and requests cancellation of matching
active work; sending that cancellation does not reclaim its slot early.
Providers retain finite deadlines, credential validation and exact-key supervisor
deduplication. They do not own a second cooldown policy or retry scheduler. See
[SPEC-provider-attempt-retries](SPEC-provider-attempt-retries.md).

Each response can authorize a refresh only until its own exclusive stop and
only while at least one of its registered foreground calls is still pending.
Calls rejected before queueing never open a window. Backgrounding, settlement,
or cancellation removes a call from the window; cancellation takes effect
immediately, even if terminal publication is pending. Losing the last call
suppresses the candidate or requests cancellation of an active refresh.

Session or agent teardown, route, Provider, model, tool, system-prompt, prefix,
or policy change invalidates applicable work. Approval waits admit nothing
until Tau has a typed finite-deadline approval operation. No scheduler state is
journaled or restored.
