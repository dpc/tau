---
name: tau-e2e-testing-deterministic
description: Run and diagnose Tau's always-on deterministic fake-provider end-to-end tests.
---

# Deterministic fake-provider E2E

These tests require PID 1 or a subreaper to reap orphaned descendants.
The fixture reaps its direct child. Crash tests kill a private process group
and wait for it to disappear before restarting; even one zombie keeps the
group visible.

On Linux, install `tini` on `PATH` and run the headless acceptance lane under it:

```sh
tini -s -- env -u TAU_VCR cargo nextest run -p dpc-tau-e2e-tests --test deterministic_provider --no-tests=fail
```

Inside a test container started with `docker run --init`, omit `tini -s --`.
Docker supplies the reaper.

Run the network-denied CI-equivalent lane with:

```sh
nix build -L .#ci.tests
```

The focused fake-provider command builds exact-path `tau-e2e-fake-provider`
and `tau-e2e-test-dummy` subprocesses. Controlled core-shell cases also need
the universal `tau` binary from `cargo build -p dpc-tau`. They execute live
local commands, not provider requests. No credentials or Internet access are needed.

Set `TAU_E2E_KEEP_ARTIFACTS=1` during local diagnosis to retain successful
private roots. Panic failures retain them automatically and print the path.
Artifacts include generated config/scenario, durable typed session events,
extension stderr, and the bounded semantic fake-provider trace.

This focused fake-provider command covers the harness/provider extension seam
and one deterministic dummy-tool continuation. It does not cover
provider-builtin, ChatGPT lowering/parsing, WebSocket behavior, production
retries, universal packaging, or terminal rendering. Keep transcript
replay separate.

`nix build -L .#ci.tests` builds and runs the complete network-denied CI test
derivation: workspace tests plus its deterministic post-checks. One separate
post-check pins the exact current-profile `tau-ext-provider-builtin` through
`TAU_E2E_PROVIDER_BUILTIN_BIN`; a direct unpinned workspace run intentionally
skips that test. See `docs/testing.md` for the direct pinned invocation. This
E2E covers a keyless loopback Chat Completions 429 park and ordinary manual
retry release, not automatic expiry or broader retry behavior.

For blob persistence (including format or path changes) or prepared-media replay, build and pin the Linux candidate and run [\`provider_builtin_retry\`](../../../docs/testing.md#exact-provider-builtin-subprocess-acceptance); if you rename a format, search the whole tree for old filenames and distinguish intentional legacy fixtures from behavioral tests.
