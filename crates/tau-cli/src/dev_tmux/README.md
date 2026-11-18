# Manual tmux E2E helper

The hidden `tau dev tmux` helper starts a real Tau binary in a private tmux server
and defaults to scratch HOME/XDG state. The outer dispatch path does not load or
validate normal harness configuration. It rejects startup overrides that require
normal harness config resolution.

`start` generates a fresh temporary root when you do not supply one and prints it
before fallible setup. `capture`, `send`, and `stop` retain the deterministic
historical fallback root when you do not supply a root. For a generated root, use
the commands printed by `start`.

For provider access, the helper reads `testing.yaml` and explicitly allowlisted
credential-free provider profiles from the real Tau config directory. Missing or
empty configuration produces a warning and keeps the child local-only. Non-empty
`testing_providers` values are exact extension/provider allowlist pairs; there is
no all-providers mode. Only matching regular credential-free settings files and
typed credential subtrees may be copied. General config, sessions, logs, and
unrelated profiles are never copied. Config profile leaf symlinks may resolve to
regular read-only deployment files outside the canonical config instance root.
Broken links and non-regular targets fail closed. Mutable state, Secret, and
destination path traversal, symlinks, non-regular files, and unsafe entries fail
closed. A config/state duplicate causes failure rather than a choice of source.
Before copying, the helper applies the runtime profile bounds independently to each
allowlisted provider extension instance: at most 4,096 profiles per instance,
at most 1 MiB per profile, and the shared merged snapshot byte limit per
instance.
The scratch Tau enables every extension instance named by the allowlist. The
canonical `provider-builtin` instance inherits its built-in component identity;
renamed instances receive exact scratch-only built-in component suffix and
provider-role configuration.
For an inherited config profile, the helper copies the resolved settings,
without copying parent profiles or their credentials.
For a materialized API-key profile with a named-secret binding, the helper
removes only that binding from the scratch copy after copying its typed
credential. The scratch profile is a direct-entry snapshot: it preserves the
credential identity, slot, and other settings across scratch startup and
restart, but does not import source declarations or follow later source
changes. The real profile and credential remain unchanged. Direct-entry,
OAuth, and keyless profiles retain their existing copy behavior.

The trusted-local process and scratch-cleanup boundaries are described by
[`ARCH-tau-cli`](../../specs/ARCH-tau-cli.md).
Provider access allowlists exact `(extension instance, provider)` pairs and
copies only those settings files and secret subtrees into private scratch state,
as required by
[SPEC-extension-secret-storage](../../../../specs/SPEC-extension-secret-storage.md).
