# ARCH-tau-provider: Shared provider runtime policy

`tau-provider` owns provider-neutral storage, retry/repetition helpers, the
immutable outbound network policy used by built-in backends, and bounded
provider-neutral materialization for Tau's shared summary-compaction fallback.
Backend crates still own wire request lowering. This crate does not own
providers, session state, logical retry scheduling, or provider response
semantics.

The crate also owns the doc-hidden, unstable scalar carrier for
disabled-by-default backend-stage TRACE diagnostics. Backend adapters select it
once from the dedicated target and mark only boundaries they actually own; the
carrier emits one fixed-cardinality process-local observation and has no
protocol, event, journal, capture, or supported API representation. Disabled
selection constructs no carrier and takes no observation clock.

The shared provider debug-capture writer accepts already-serialized request and
response metadata through one bounded process-wide nonblocking FIFO. Its
detached worker zstd-compresses records and synchronously flushes a dedicated
non-journaled protocol message with typed session and closed prompt/operation
attribution and opaque bytes. Separate diagnostic limits cap raw JSON and the
complete encoded frame at 16 MiB each. The client admits frames up to 8 MiB,
below the 32 MiB outer protocol ceiling. The client can therefore drop a
capture that fits both diagnostic limits, even when the queue is empty.
Overload, compression or protocol failures, and process exit can also lead to
capture loss. Capture compression and harness filesystem work remain detached
from provider request execution and terminal generation. Capture and terminal frames
share the ordinary non-preemptive extension IPC writer: a terminal queued after
an already-started capture frame waits for that frame, with no capture-specific
terminal gate, priority scheduler, or second stream.

Eligible exact-capture attempts may also retain one
`tau.provider_attempt_timing` scalar record, capped at 8 KiB before
the same FIFO admission. The shared carrier reuses already-owned monotonic stage
observations and adds only fixed first-seen milestones; it retains no event list,
payload, provider prose, endpoint, or credential. Backend adapters supply their
existing prompt, model, attempt, workload, outcome, and nullable coverage facts.
The record creates no canonical timing, usage, event, journal, scheduler, reader,
writer, or retention authority. Its extra FIFO job can increase best-effort loss
of other captures under saturation.

Scalar `cache-diagnostic` captures additionally reserve a full 256-KiB record
through transport completion, capped at 64 reservations / 16 MiB including
in-flight serialized data. Admission allocates a process-local sequence before
its nonblocking capacity check; exhaustion disables new records. Rejected,
abandoned and failed provider-side records increment a saturating known-loss
counter. Harness-side loss remains unobserved. This budget does not change
existing raw-capture limits. The executable supplies its existing build identity
locally; no normal extension/configuration wire field is introduced.
Operation captures use a separate constructor that admits only scalar metadata;
they expose no prompt identity and cannot create a new raw-capture class.

The harness authenticates the configured Provider instance, accepts only known
durable-session attribution, derives
`debug/provider-requests/<instance>/`, and writes through a second bounded
best-effort worker without inspecting or decompressing the blob. Capture
directories and files are owner-only. The Provider receives no writable capture
mount or host capture path.

Provider startup captures one `Arc<OutboundNetworkPolicy>` and injects it into
each backend runtime. The snapshot selects lowercase proxy variables before
uppercase equivalents, applies DNS-free `NO_PROXY` matching, and optionally
loads the bounded `TAU_PROVIDER_CA_BUNDLE`. Invalid selected configuration
remains an immutable typed error until restart.

The policy constructs explicit async reqwest clients with redirect and
environment discovery disabled. HTTP/WS targets select the HTTP proxy class;
HTTPS/WSS targets select the HTTPS class; both fall back to ALL_PROXY. A selected
proxy is the only route. TLS always uses the platform verifier plus strictly
parsed additive roots. HTTP routes negotiate and decode gzip and zstd responses;
their existing body limits and transport-byte accounting apply to the decoded
payload. WebSocket upgrade requests carry the same HTTP content-coding
advertisement, but WebSocket frames do not use HTTP response decoding.

Explicit Chat Completions Unix-socket profiles use the same HTTP policy with a
fixed filesystem socket, no DNS or proxy selection, and no TCP fallback. This
route is independent of the startup proxy and TLS configuration.

Transport failures expose closed route, phase, and category facts, with optional
typed source facts. Classification uses reqwest predicates and examines at most
eight error sources, including an I/O error's inner `get_ref` source. It retains
only closed reqwest predicate categories, a TLS marker, a standard I/O
error kind, and any OS error number exposed by a typed I/O source. It uses
no source text or string heuristics. Classification is diagnostic only and does
not change routing or retry decisions. Provider
backends retain ownership of HTTP/provider status classification and product
behavior. See [SECURITY.md](../SECURITY.md) for the threat boundary and
[the repository gate](../../../specs/GATE-provider-backend-split-and-codex-ws-only.md)
for confirmed authority.
