## Workspace

- `crates/` contains the major code components.
- This project uses the Linked Specs convention; consult the `linked-specs`
  skill before working with specs or governed code.
- `FEATURES.md` — major feature tour.
- `SECURITY.md` — reporting guidance and technical trust-boundary entry points.
- `docs/` — focused design and feature notes.
- `**/README.md` — component-specific human-oriented documentation where
  present.
- `**/AGENTS.md` — scoped agent instructions; read every applicable file before
  modifying code.
- Use standalone Rust crates under `utils/<name>/` for new repository
  utilities, not Python scripts. See [contributor tooling](utils/README.md).
- Before raising security or denial-of-service requirements for IPC, identify the
  documented boundary in `SECURITY.md`: configured local extensions, cooperative
  inter-harness peers, and genuinely untrusted external ingress are distinct.
  Do not expand an unrelated feature into adversarial local-IPC hardening without
  an approved threat-model change.
- Before changing event-log/journal or harness-extension interface semantics,
  read `specs/GATE-persistence-and-extension-interface-change-approval.md` and
  follow its significant-change approval threshold and correctness exemptions.
  Do not require separate confirmation just because a routine correctness fix
  touches stored state, replay, shared types, or turn handling. Do not hide
  significant semantic choices in unrelated work or create another gate unless
  the user explicitly requests one.
- Before designing a multi-stage event-log operation, read
  `specs/GATE-atomic-event-log-publication.md`.
- Treat logging and `tracing` sink I/O under
  `specs/ARCH-logging-io-analysis.md`; do not expand that exception
  to protocol, persistence, extension stderr draining, or other functional I/O.

## Verification

- Use `cargo check --workspace --all-targets` to check Rust code.
- Use `cargo nextest run` for tests and `treefmt` for formatting.
- To verify which tests a filter selects, use `cargo nextest list --no-pager`
  or add `--status-level pass` to the focused run.
- For Cargo and nextest `-p`, use the manifest's `[package].name`
  (e.g. `dpc-tau-cli`, not the directory name `tau-cli`).
- Cover relevant edge cases in the first focused test pass. For lifecycle
  changes, exercise the replay boundary and late completions after retirement.
  For optional integrations, assert that the disabled path makes no attempts
  to invoke the integration, and check argument boundaries with nontrivial
  inputs. For codemode, see the [worker-enabled test recipe](docs/codemode.md#tests).
- After implementation and focused regression tests pass, start one independent
  review of the fixed candidate. While that review runs, run
  `cargo nextest run` for the affected packages; use the workspace suite for
  cross-cutting changes such as compaction. Keep the candidate and source
  unchanged until both complete, so review and tests do not race mutations.
  Address any findings, rerun affected checks, and do not repeat an
  already-passed equivalent test on an unchanged candidate merely because
  review began.
- A change is ready once its focused checks and independent review pass.
  Run SelfCI once for the ready stack when advancing a branch.
  To advance trunk, use `selfci mq add --wait <commit-id>` on the finished tip;
  the queue runs CI and advances trunk on success.

## General guidance

- Handle brief transient failures within the original tool call. Wait for a
  capacity notification if available; otherwise use bounded backoff. Preserve
  the call's deadline, cancellation handling, authority, resource limits, and
  single terminal outcome. Retry only the smallest operation you know did not
  take effect or that is explicitly safe to repeat. An error string, timeout,
  or disconnect alone does not establish that a side effect did not happen.
  Keep runtime loops responsive and test recovery, retry exhaustion,
  cancellation, and absence of duplicate effects.

- Before adding or modifying model-visible tool results or context formatting,
  read [SPEC-context-output-formatting](crates/tau-harness/specs/SPEC-context-output-formatting.md).
  Producers provide semantic values. Shared `ToolResponse` serialization and
  registered envelope serializers own distinct presentation boundaries; do not
  hand-build competing formats.

- This project is still very immature; backward compatibility is not required.
- When debugging existing Tau sessions, consult the
  `tau-self-knowledge-debugging` skill.


## Compaction prevention checklist

- Before changing `ContextItem`, standalone terminal handling, `AgentCompacted`,
  compact-request lowering, compact-response parsing, or opaque raw replay,
  consult `specs/SPEC-compaction-and-context-recovery.md`. For Codex request
  lowering, response parsing, or opaque replay, also consult
  `crates/tau-provider-codex/specs/ARCH-tau-provider-codex.md`.
- Update or run the named oracle coverage that applies: proto
  `compaction_window_accepts_provider_item_and_rejects_harness_trigger`,
  harness `standalone_rejections_do_not_mutate_context_or_compaction_authority`,
  core `standalone_compaction_opaque_windows_match_live_append_and_cold_replay`,
  and deterministic E2E
  `deterministic_opaque_standalone_compaction_replays_after_clean_restart`.
- Compact request lowering must also update or verify the exact
  `responses-compact-standard.json` and `responses-compact-lite.json` Codex
  fixtures. Compact-response parsing and opaque raw replay must verify
  `responses-compact-output.json`. Do not replace these focused rejection and
  live/replay oracles with broad matrix coverage.
- Before changing automatic-compaction policy scheduling, canonical terminal
  ownership/validation, `AgentPromptStarted.outer_turn_id`, outer-turn
  finishing, or retained completion retry, preserve focused initial- and
  post-tool-continuation oracles for both normal and canceled terminals. Assert
  the canonical terminal, outer-turn finish, and protected standalone start are
  each durable at most once; assert successful publication leaves no retained
  completion; and verify live append, cold replay, and the applicable restart
  cut. Keep manual, before-inference, reactive-overflow, and provider-shape
  coverage in their owning focused suites rather than multiplying a broad
  matrix.

- Before introducing a new free-form payload kind, or reframing an existing one, in the shared generic user-role `ContentPart::Text` carrier, read [`GATE-new-generic-user-payload-envelopes`](specs/GATE-new-generic-user-payload-envelopes.md) and [`SPEC-context-output-formatting`](crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes); use the shared registry rather than a component-local provenance wrapper. Typed tool results and the system/developer prompt channel are outside that rule.
