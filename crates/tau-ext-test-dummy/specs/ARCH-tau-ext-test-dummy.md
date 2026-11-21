# ARCH-tau-ext-test-dummy: tau-ext-test-dummy architecture

`tau-ext-test-dummy` is a disabled-by-default fixture extension for Tau harness
tests. It is not user-facing functionality.

The extension is intentionally small:

- it performs the standard stdio extension handshake;
- it registers `restart_test_dummy` and the image-only
  `typed_image_test_dummy` in the `test` tool group, plus the disabled-by-default
  `provider_context_raw_message` fixture tool;
- it subscribes to `tool.started` and ignores replay-marked deliveries before
  performing restart/tool-result side effects;
- it intercepts `agent.prompt_submitted` and rewrites whole-word ASCII `tao` to
  `tau`.

The prompt interceptor must preserve prompt identity and routing fields
(`agent_id`, `message_class`, `originator`, display metadata, and context id)
and only change `text`.

The `restart_mode` config exists to make harness tests deterministic:
`random` preserves the historical random exit-or-error behavior, while
`success`, `error`, and `exit` force the corresponding outcome.
`typed_image: true` enables `typed_image_test_dummy`, which returns one fixed
in-memory 1×1 PNG as native typed provider content plus a
bounded text result. Captured Blob policy uses the existing verified SDK
upload flow; Inline preserves the fixed bytes. One active upload retains its
call/session and cancellation cleanup. It exists only for deterministic replay
acceptance and does not directly read, decode, or write image files.
`provider_context_raw_message: true` enables a closed message-bridge fixture
tool. Its exact `agent_id` and `text` arguments publish one
`message.delivered_reported` fact and return one fixed success. Only the
provider-context placement E2E enables it; the extension otherwise leaves the
tool unregistered. The process declares the existing static `MessageBridge`
peer capability during handshake because capabilities precede configuration;
the report-producing tool remains absent unless this config flag is true.
`hold_no_side_effect` is a closed lifecycle mode: it acknowledges one live
invocation with correlated transient progress only after a worker reaches its
wait point, then waits for exact cancellation or a fixed terminal deadline.
Cancellation joins the worker and reports cancellation; disconnect and teardown
join it without terminal output.
`hold_until_success_release` is a separate test-fixture mode. For each invocation,
the caller creates and owns a private `0700` root, configures a fresh absent
`release_socket_path` below it, and generates `release_nonce`. The extension
binds and later removes only the socket leaf. It starts one worker, reports
readiness, and only then arms release. It accepts newline-delimited JSON frames of at
most 4096 bytes (including the newline), with the exact closed shape
`{"call_id":"…","release_nonce":"…"}`. Only an exact match for the active call
and configured nonce reports the normal `restart succeeded` result. Malformed,
oversized, duplicate, stale, and mismatched frames cannot release the hold.
Readiness and each admitted frame assembly remain bounded. No independent
elapsed-time deadline can race authenticated release, correlated cancellation,
or extension shutdown; listener and client-configuration failures continue to
settle fail closed.
Cancellation and shutdown wake the notification-driven worker. Cancellation,
disconnect, and teardown join all owned threads and remove the socket without
synthesizing success.
`exit_once_then_success` is a distinct closed respawn fixture mode. Its caller
owns a private `0700` root and supplies one fresh absent absolute
`exit_once_marker_path` below it. After correlated readiness progress, the
first live invocation atomically claims that regular-file leaf with
`create_new` and exits without a terminal. A replacement checks the regular
marker and emits the ordinary `restart succeeded` terminal. Missing, relative,
or unusable configuration, a missing parent, a non-regular marker, and
filesystem errors fail closed; the initially absent marker leaf is the intended
first-use case. This mode has no timing, call-count, exit-code, or general
event-scripting control.

Both hold modes transfer their selected result, error, or cancellation outcome
to the protocol loop over an unbounded internal channel. The loop keeps
the active hold ownership until checked ordered terminal publication succeeds.
Publication failure exits the extension so harness disconnect cleanup settles
the retained call. Readiness progress remains optional detached output.

Restart replies (`success` `tool.result_reported` and error
`tool.error_reported`) must echo the
incoming `ToolStarted.originator`; they must not synthesize
`PromptOriginator::User`, because extension-originated invocations rely on the
originator for correct routing/classification.

This crate is a local test fixture and should remain disabled in normal user
configuration.

Security-relevant boundaries:

- Communication is limited to the trusted local Tau extension stdio protocol
  and the fixture-private Unix release socket described above.
- Apart from its closed fixture modes, the crate does not read or write files,
  persist state, access secrets, open network connections, or spawn
  subprocesses. `hold_until_success_release` creates and removes one configured
  socket. `exit_once_then_success` atomically creates or checks one configured
  caller-owned marker leaf. The disabled `configure_user_data_probe` uses the
  harness ExtensionData API during Configure to replace exactly the User-scope
  `configure-probe` leaf with the fixed bytes `configured`.
- Config parsing rejects unknown fields and invalid `restart_mode` values.
- `typed_image_test_dummy` is foreground-only and accepts no arguments or
  runtime control; it appears only when `typed_image: true`.
- `provider_context_raw_message` appears only when explicitly enabled and can
  publish only the existing message-bridge report shape to its exact argument
  target. It adds no new harness or extension protocol.
- `hold_no_side_effect` accepts no tool arguments or external control, permits
  one active worker, bounds readiness at one second and terminal waiting at ten
  seconds, and joins that worker on cancellation or shutdown.
- `hold_until_success_release` permits one externally released worker and
  arbitrates release, cancellation, and shutdown so exactly one outcome wins.
- `exit_once_then_success` permits only its one absolute marker path and
  performs one atomic first-use claim; replayed starts do not claim it, report
  a terminal, or exit the extension.
- Replayed `tool.started` deliveries are ignored so historical events cannot
  retrigger tool replies or extension exits.

Prompt interception is deliberately narrow. It changes only prompt text and
must preserve routing and identity fields so hidden/internal or extension
originated prompts do not become user-visible prompts by accident.

The cross-crate interrupted-tool acceptance that consumes the hold mode is
specified by
[SPEC-tau-e2e-deterministic-provider](../../tau-e2e-tests/specs/SPEC-tau-e2e-deterministic-provider.md).
