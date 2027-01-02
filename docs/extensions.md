# Configuring extensions

This checkout declares protocol **30.5** in `crates/tau-proto/src/lib.rs`.
Use extensions with a compatible protocol major. Tau rejects executables
built for an older major before configuration. If the major matches but
the minor differs, Tau admits the extension on a best-effort basis and
warns you. Cargo SDK package versions do not identify wire revisions.

Extension inputs maintained in other projects may have different release
and compatibility status. Check their pinned revisions and the projects
that maintain them before enabling those extensions.

This checkout pins external extensions built against SDK 0.72.0 (protocol
30.0). Avoid duplicate tool names with these versions. See the
[SDK release notes](sdk-releases.md) for observer handling in protocol 30.3
and later.

## Upgrading the ext-shell filesystem lock backend

Before upgrading or downgrading, pause new mutating work and let running
commands finish before you stop ext-shell. Before you delete the registry
or restart ext-shell, make sure any detached shell jobs still writing to
locked directories have finished.

The filesystem lock registry switches from JSON to CBOR but keeps the name
`registry.json`. Both versions use the same path and reject each other's
format. If the registry file is missing, ext-shell starts with an empty
registry. The memory backend is unaffected.

For each shared lock state directory:

1. Stop all ext-shell instances that use the directory. Prevent any harness
   from respawning them during the cutover.
2. Delete `registry.json` if it exists. Keep `registry.lock`.
3. Start only instances running the upgraded version.

To downgrade across the same format change, follow the same steps: stop all
instances and prevent respawns, delete the CBOR `registry.json` while keeping
`registry.lock`, then start only instances running the older version.

Set the directory with `dir_lock.state_dir`. On Unix, the default is
`$XDG_RUNTIME_DIR/tau/ext-shell-dir-locks`. If `XDG_RUNTIME_DIR` is unset,
the default is `${TMPDIR:-/tmp}/tau-ext-shell-dir-locks-$USER`. Check these
variables in the ext-shell process environment. If `USER` is absent,
ext-shell uses `unknown`.

## Extension-owned guides

The separately maintained PIM, Rostra, XMPP, Telegram, Discord, standalone
GitHub, Swarm, Slack, and Zulip packages own their model-loadable guides.
Tau does not embed duplicate copies. Before readiness, enabled and successfully
configured extensions declare immutable installed Markdown through session
discovery. Search for `tau-self-knowledge-ext-<extension>` with the `skill`
tool (`github-standalone` for standalone GitHub). Hidden guides remain
searchable and loadable by name; Telegram retains its enabled description
advertisement. Discovery grants no tools or live-service access.

Supported packages include their `share/tau-ext-<extension>/skills/` assets.
Preserve the package layout, including PIM's companion harness YAML (also
inlined in its guide). A copied executable or bare Cargo installation without
assets is not a supported guide installation: the extension may warn, publish
an empty skill snapshot, and otherwise remain ready. Follow the owning
project's distribution requirements; Discord's Nix-built archive still needs
its Nix runtime closure and is not a portable standalone binary.

Existing agents retain frozen inventories and installed paths. Keep the
immutable assets available for those agents' lifetimes. Disconnecting a producer
removes its contribution for new agents, not existing ones. Installing a new
package does not hot-reload existing agent inventories. When an extension is
disabled or its guide is unavailable, use Tau's generic configuration guide
and the owning project's installation documentation.

## Rhai local scripting

`std-rhai` launches the separately installed `tau-ext-rhai` executable from
`PATH`. It remains disabled by default. The `tau` binary no longer bundles
Rhai or accepts `tau component ext-rhai`. Existing script configuration, tool
role, callbacks, subscriptions, interceptions, and direct trusted shell behavior
are unchanged.

Tau pins the standalone Rhai source through its public Radicle Git endpoint,
re-exports the `tau-ext-rhai` Nix package, and includes it in the native
distribution.

From a Tau source checkout, build and install the pinned extension before
enabling it. The same commands also work in a standalone Rhai checkout:

```sh
nix build .#tau-ext-rhai
nix profile install .#tau-ext-rhai
```

For a temporary test, put that build's `result/bin` on the new harness process's
`PATH`, or set `extensions.std-rhai.command` to the executable path. Installation
does not enable the extension or restart an existing harness.

```yaml
extensions:
  std-rhai:
    enable: true
    config:
      script: "/home/me/.config/tau/hooks/demo.rhai"
      vars:
        greeting: "hello"
```

Relative script paths still use the extension process cwd. Rhai scripts are
trusted local code, not a sandbox; their direct shell jobs do not use ext-shell
directory locks. Tau retains the model-loadable `tau-self-knowledge-ext-rhai`
skill, including script APIs and examples, so configuration help remains
discoverable while the standalone installation supplies its own copy as data.

## Who supplies filesystem isolation?

Supervised extensions and their launcher wrappers receive the bare active session
ID in `TAU_SESSION_ID`. Tau sets it on every launch, including respawns, so
wrappers can display the session alongside the project directory.

By default, Tau sets up Linux user and mount namespaces before running the
first executable in a supervised extension’s argv. If setup fails, Tau stops
the launch. To manage filesystem isolation yourself, set this at the top level
of `harness.yaml`:

```yaml
extension_filesystem_isolation: external
```

This setting covers **all** supervised launches and respawns, including
configured prefixes and memory-only previews. Tau installs no mounts, so
`tau_state_access`, its environment override, and `tau_runtime_socket_access`
do not limit what the child can see. Protect state and credentials in your
external sandbox, provide any writable instance directories the extensions
need, and keep harness sockets out of reach of `core-shell` and its
descendants. Stdio protocol grants stay the same. A process running as the
same user can reach operator RPC through any operator socket it can access.
Providers receive `Configure.settings_files` as before, without a Tau-mounted
copy.

To run every configured extension through a deployment launcher, set the
top-level `extension_outer_prefix`:

```yaml
extension_filesystem_isolation: external
extension_outer_prefix: ["/path/to/extension-launcher", "--"]
```

Tau prepends the literal arguments once to the resolved instance argv
(`prefix + command + suffix`), with no shell parsing. This applies to initial
launches, respawns, diagnostic harnesses, and `tau dev preview-declarations`.
Instance and profile overrides can clear the instance `prefix`, but cannot
remove the outer prefix.
A nonempty list requires `external` mode. In any mode, omit the setting or use
`[]` to leave the argv unwrapped by an outer launcher.

Before supervised runtime exec (including diagnostic harnesses), Tau clears
effective, permitted, inheritable, and ambient capabilities and sets
`no_new_privs`. In `external` mode, Tau leaves the capability bounding set
unchanged. The wrapper must work without gaining privileges from exec. Both
runtime isolation modes require Linux. Omit `extension_filesystem_isolation`
or set it to `harness` to use the protections below.
The declaration-only collector uses the same resolved argv without these
runtime pre-exec protections; the deployment launcher still runs.

## Tau-state access

Persistent supervised extensions receive the real Tau-state tree recursively
read-only by default. Use `hidden` to hide unrelated state:

```yaml
extensions:
  narrow-integration:
    tau_state_access: hidden
```

`TAU_EXTENSION_TAU_STATE_ACCESS=hidden|read_only tau` overrides every
supervised extension in one new persistent daemon. A memory-only harness still
forces `hidden` afterward. `tau attach` ignores this variable and other ambient
daemon-launch overrides. It rejects explicit daemon-launch flags. Tau strips
this variable from extension child environments. Secrets stay masked in every
mode. Both modes restore only the extension's own durable state directory
read-write. Providers additionally receive their selected credential-free
settings read-only. Provider captures cross the
extension protocol as bounded opaque zstd blobs; the harness alone derives and
writes their session/instance paths.

A selected profile can set the global default for that daemon without using the
process-wide environment force:

```yaml
profiles:
  rostra-bot:
    tau_state_access: hidden
```

The profile value loads after base files and before `--harness-config`.
An explicit `extensions.<name>.tau_state_access` remains the per-instance
override, and `TAU_EXTENSION_TAU_STATE_ACCESS` remains the final process-wide
force.

The read-only default improves debugging and cooperative extension
introspection. It also means every configured supervised extension in a
persistent harness can read other Tau session and agent state unless `hidden`
is selected explicitly. Memory-only harnesses always force `hidden`, create no
host state, and mask an existing state root if one exists.

The recursive read-only mount operation requires Linux 5.12 or later.
Tau never weakens a restricted mount to accommodate an older kernel:
`mount_setattr` failure fails supervised extension startup closed.

## Live bearer sockets

With [explicit grants](sharing.md#live-socket-capabilities), call
`ClientHandle::sockets()` after runtime Configure. Run blocking operations on
application workers.

To publish, call `listen_capability()` for a shareable reference and a private
`CapabilityListener`. Wait for an `offer()`, check `is_cancelled()` while
preparing one backend connection, then call `accept()` to get a `Stream`.
To reject an offer, drop it.

To connect, call `attach_capability(reference)` to get an `Attachment`, then
call `open()` once per stream. Keep the listener and attachment alive. Call
`close()` to interrupt other workers, and handle ambiguous opens without
automatic retries.

Use the [core-shell socket tools](sharing.md#use-sockets-from-core-shell) to
grant access to exact backend addresses and create agent-owned Unix forwards.

## Runtime socket discovery

Tau presents an empty read-only view of the harness runtime socket directory to
every supervised component by default. Thus, `tau session list --json` inside a
supervised shell can correctly return `[]` even when host-side harness listeners
are live. Run discovery outside the supervised extension namespace. A trusted
component that genuinely must discover or connect to Tau harnesses can explicitly
request the ambient runtime socket view:

```yaml
extensions:
  trusted-coordinator:
    tau_runtime_socket_access: ambient
```

This opt-out affects runtime socket discovery only. It does not weaken state or
secret masking.

For a content-free mount-namespace diagnostic, see the
[debugging self-knowledge](../crates/tau-skills/self-knowledge/tau-self-knowledge-debugging.md#runtime-discovery-from-supervised-components).

### Provider services

On Unix, set `extensions.core-shell.config.forwarded_providers` to a list such
as `[provider-builtin/development, local/fast]`. The shell binds each selected
service on its execution host, even if an extension prefix runs the shell remotely.
`$TAU_FORWARDED_CONFIG_DIR/endpoints.json` maps active exports to `version`,
`protocol`, `unix_socket`, and, for Chat Completions v1, `base_url`. The shell
reserves `TAU_FORWARDED_CONFIG_DIR` even when forwarding is disabled. The shell
can forward providers without ambient access to the parent harness runtime
sockets. Leave `tau_runtime_socket_access` at its default. See the
[client and evaluation examples](providers.md#using-a-forwarded-provider-from-the-shell).

To publish `tau-provider-<export>` from a third-party Provider, use `listen_named`
with a public JSON descriptor that includes `version` and `protocol`. For example,
an Anthropic-compatible extension could advertise `{"version":1,"protocol":"messages"}`
and serve `POST /v1/messages`; a local model extension can implement the
[Chat Completions contract](providers.md#forwarding-a-chat-completions-provider)
using `tau_provider::forwarding::ChatDescriptor` version 1. A binary protocol
can have its own identifier. Document the wire protocol and the client it
requires. Receivers can expose an unknown protocol as a byte stream without
promising a Tau profile. Publish only public metadata in the descriptor; keep
accounts, credentials, transport paths and internal settings private. The broker
routes byte streams without interpreting HTTP or model requests.

A future provider that translates between protocols should advertise the
contract it exposes to clients. Specify how it handles tools, reasoning, opaque
history, streaming, cancellation and usage.

## Rostra

The separately maintained `std-rostra` instance is disabled by default. Tau
does not bundle its source or executable. Install the Tau flake's
`tau-ext-rostra` package, ensure the executable is available through `PATH`,
and then enable the instance. The default configuration launches that
executable through Tau's normal supervised stdio extension route. The
[standalone project](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az4LrrRivcgNjJii5wzbjTvA8ttt6o)
owns its source and detailed operational documentation.

The extension runs one full Rostra client with relay-only Iroh peer transport,
Pkarr HTTPS/DNS discovery, and no direct peer-IP transport. It derives its
identity from a Tau-managed 24-word mnemonic:

```yaml
extensions:
  std-rostra:
    enable: true
    require: false
    secrets:
      rostra_identity_mnemonic: {}
    config:
      identity_mnemonic_secret: rostra_identity_mnemonic
```

Set `TAU_SECRET_ROSTRA_IDENTITY_MNEMONIC` when starting Tau. The harness
consumes it before it spawns extensions; the generic secret resolver otherwise
uses `<tau-state>/secrets/rostra_identity_mnemonic.yaml`. The extension derives
the public identity instead of accepting a duplicate ID. It remains read-only
until the first signed call; activation can create a signed node announcement
and begins best-effort background Pkarr/head publication.

The read tools are `rostra_status`, `rostra_list_posts`, `rostra_search_posts`,
`rostra_read_post`, and `rostra_get_profile`. The signed tools are `rostra_post`,
`rostra_post_news`, `rostra_edit_post`, `rostra_react`, `rostra_follow`,
`rostra_unfollow`, `rostra_update_profile`, and `rostra_vote`. Use `rostra_post`
for ordinary posts and replies, `rostra_post_news` for top-level news, and
`rostra_edit_post` to replace the body of your own post. Pass the full external
ID of the exact current local version as `post_id` and the full replacement
text as `body`; the tool rejects stale IDs.
Use `rostra_react` for reactions. A signed-tool result confirms only durable
local storage; publication is asynchronous best effort. After a timeout,
cancellation, or crash, the event may have been stored or published, so retrying
can create a duplicate.
Timeline reads cover direct following, the locally known two-hop network, and
one explicit author. They never perform on-demand synchronization, and empty
or missing results mean only that data is absent from the synchronized local
database.

`std-rostra` stores graph state, projections, synchronization metadata, and its
Iroh node secret in the stable per-instance `rostra.redb`. The store survives
Tau sessions and is not part of session journals. The extension fails in
memory-only mode. Changing the derived identity for an existing state directory
fails closed; use another extension instance or move the old directory with a
new instance name so publisher-scoped notification IDs cannot repeat. Tau
never accepts a public Rostra ID alongside the mnemonic, creates an identity,
enables direct-IP public mode, or turns synchronized posts into arbitrary
inbound messages. The mnemonic grants permanent signing authority to every role allowed
the signed tools; Tau has no human per-call confirmation mechanism.

`rostra_notifications` is agent-scoped and accepts only `{"enabled": boolean}`.
It starts at the materialization-feed tip, selects matching direct-followee
posts only, and uses the bounded durable materialization feed after lossy
broadcast hints. It suppresses self posts and historical syncs using the
database initialization and current follow-epoch timestamps. It becomes
eligible after 30 seconds of quiet or five minutes of batch age, then limits
each agent's canonical Rostra reports and normal wakes to one every five
minutes. That does not rate-limit model runs; normal busy-agent batching can
coalesce or delay them. Reports are count-only, lossy wakes: their body is
`Rostra received 1 new followed post.` or `Rostra received {count} new followed
posts.` The generic authenticated external-message envelope is the sole
provenance/trust wrapper. A wake contains no post body, ID, author, tags, or
timestamp; inspect the current following timeline with
`rostra_list_posts({"timeline":"following"})` and `rostra_read_post`. That
cannot recover the exact announced batch.


## Zulip

The separately maintained `std-zulip` instance is disabled by default. Tau does
not bundle its source or executable. Install the Tau flake's `tau-ext-zulip`
package, ensure the executable is available through `PATH`, and then enable the
instance. The default configuration launches that executable through Tau's
normal supervised stdio extension route. The
[standalone project](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az2LFTBWK7VpAwC3Bpxohkh91aqXd)
owns its source and detailed operational documentation.

Tau retains the `std-zulip` instance name, empty default configuration,
managed-secret delivery, per-instance state and checkpoint locations, publisher
identity, tool prefixing, and role policy. Enabling the instance requires an
explicit Zulip site, bot credentials, stable identity key, and route policy.
Running a separate executable does not widen its ingress, reply, reaction,
proactive-send, or catch-up authority.

The automatic-receive revision requires a Tau build with the receiver-admission
fix and an extension binary compatible with the harness protocol major. Verify
the installed binary against its owning project's compatibility guidance. In
receive mode, `register_on_start` defaults to `false`: a saved eligible manual
designation resumes, but Tau does not select or create an initial receiver. Set it
to `true` to select an existing eligible receiver automatically; optional `role`
also constrains self-registration and is required for lazy creation after admitted
input. The installed extension's README owns the exact schema and migration
details. Send-only and separately granted send, reaction, and attachment authority
remain independent.

The Zulip package owns `tau-self-knowledge-ext-zulip`; Tau no longer embeds a
duplicate. Nix packages and native release archives include the Markdown under
`share/tau-ext-zulip/skills/`. Preserve that layout when copying an installation.
A bare executable without matching assets retains bridge behavior but contributes
no skill. There is no checkout or user-config fallback. An enabled, successfully
configured instance publishes the guide through session discovery for new and
restored sessions, including in send-only mode. Tau advertises the description
lazily as extension data. Loading the guide grants no tools or Zulip access.
Disabled or absent instances do not contribute the guide. Keep immutable package
assets available while existing agents reference them; their inventories do not
hot-reload on reconnect.


## PIM

The separately maintained `std-pim` instance is disabled by default. Tau does
not bundle its source or executable. Install `tau-ext-pim`, ensure it is
available through `PATH`, and enable the instance. The removed `std-email`
alias must be renamed to `std-pim`, and its configuration must use the nested
`config.email` module shape.

The standalone `tau-ext-pim` project owns its source plus the authoritative
email/calendar configuration, OAuth, storage, approval, security, and testing
documentation. Tau retains the standard instance name, managed-secret
delivery, per-instance state paths, tool prefixing, role policy, action routing,
and terminal redaction behavior. Running a separate executable does not change
those boundaries.


## XMPP

The separately maintained `std-xmpp` instance is disabled by default. Tau does
not bundle its source or executable. Install the Tau flake's `tau-ext-xmpp`
package, ensure the executable is available through `PATH`, and then enable the
instance. The
[`tau-ext-xmpp` project](https://radicle.network/nodes/radicle.dpc.pw/rad%3AzpN6uwkd6ok9qRAX5yZaF7w8xzDd)
owns the authoritative XMPP configuration, security, lifecycle, and testing
documentation. Verify the installed extension's protocol compatibility
against this checkout before enabling it. The removed
`muc.room_prefix` key is an error; `muc.room_template` controls the complete
room localpart.

Tau retains the `std-xmpp` instance name, empty default configuration,
managed-secret delivery, per-instance state paths, publisher identity, tool
prefixing, and role policy. It launches the external executable through Tau's
normal supervised stdio extension route. Running a separate executable does not
change its allowlist, routing, registration, readiness, or delivery boundaries.


## Tau Swarm

The separately maintained `std-swarm` instance is disabled by default and
optional (`require: false`). Tau does not bundle its source or executable.
Install `tau-ext-swarm`, ensure it is available through `PATH`, and then enable
the instance. Its standalone project owns the authoritative configuration,
bounds, retry, process-memory semantics, and implementation tests. The
extension speaks Tau protocol 30.0 using exact registry SDK 0.72.0 and registers
the agent-scoped `task_info`, `task_blocker`, and
`task_update` tools, but none is model-visible by default even after the
extension starts. Opt in deliberately for selected roles:

```yaml
agents:
  role_groups:
    engineer:
      enable_tool_groups: [swarm]
```

Use `enable_tools: [task_info]`, `[task_blocker]`, or `[task_update]` for one
exact tool instead. The old names do not remain as aliases. If the extension
uses `tool_prefix: work`, use `work_swarm`, `work_task_info`,
`work_task_blocker`, or `work_task_update` in role policy.




Tau extensions are separate processes configured under `extensions` in
`harness.yaml`. Run `tau init` to generate the normal configuration files.

An extension entry can:

- use `enable: false` to stay completely disabled;
- use `require: false` to let startup continue, with a visible notice, when an
  enabled extension cannot initialize;
- set `startup_timeout_seconds` from 1 through 3,600 to bound its own
  successful-spawn-to-`Ready` interval; ordinary extensions default to two
  seconds, while external `std-rostra` defaults to ten seconds for local
  database upgrade and compaction work;
- set its command argv with `command`, wrap it with an argv `prefix`, or set its
  process working directory with `cwd`;
- pass extension-specific data through `config`;
- declare the Tau-managed secrets that the harness may inject; and
- set `tool_prefix` to distinguish tools from multiple configured instances.

The built-in provider extension stores authenticated-profile credentials in its
private Secret scope. Supported local-compatible settings may instead contain
an explicit keyless marker and have no Secret record. See
[providers](providers.md#scoped-provider-credentials) for rotation and restart
semantics.

For example:

```yaml
extensions:
  core-shell:
    prefix: ["ssh", "workstation"]
  std-slack:
    enable: true
    require: false
    tool_prefix: work
  custom-tool:
    command: ["/usr/local/bin/custom-tau-extension"]
    cwd: /srv/project
    config:
      mode: concise
```

`prefix` wraps the process argv; it is useful for `ssh`, `docker exec`,
`bwrap`, and similar launchers. Setting an explicit `command` on a built-in
extension clears its inherited `suffix`; supply `suffix` explicitly too when
the replacement command still needs those trailing component arguments.

To override the argv wrapper for a built-in or base-configured extension, set
`profiles.<profile>.extensions.<name>.prefix`. Omit `prefix` to keep the wrapper
from the previous layer, give a nonempty list to replace it, or set it to `null`
or `[]` to clear it. This leaves `command`, `suffix`, and `config` unchanged.
Tau merges profile `config` patches separately. Later profiles can override
earlier ones, and `--harness-config` overrides apply after all profiles.

`tool_prefix` is unrelated: a prefix of `work` exposes a logical tool such as
`tickets` as `work_tickets`. It applies to tool names, aliases, and groups,
but not to actions, tags, schemas, or prose. Changing it requires restarting the
extension. Exact role policy uses the final prefixed names.

Extension-specific settings remain under `config`.

The separately maintained `std-slack` instance is disabled by default. Tau does
not bundle its source or executable. Install the Tau flake's `tau-ext-slack`
package, ensure the executable is available through `PATH`, and then enable the
instance. Tau launches it through the normal supervised stdio extension route.
The
[standalone project](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az3NJhEtKWCbHPa28wDQSYJ8eEfBjg)
owns its source and detailed setup documentation. Its Cargo README installation
instructions remain conditional on a future registry publication.

Tau retains the `std-slack` name, role, configuration, managed-secret delivery,
per-instance state and checkpoint locations, publisher identity, tool
prefixing, network policy, and stdio supervision semantics. Running a separate
executable does not widen its ingress, reply, reaction, proactive-send, or
dynamic-DM authority. The standalone project owns the detailed setup,
migration, security, routing, testing, and troubleshooting documentation.
The pinned executable speaks Tau protocol 30.0 using exact registry SDK 0.72.0.
The removed `prefix_agent_id` option is rejected; replies and proactive sends use the
agent-supplied message unchanged.

The Slack package owns `tau-self-knowledge-ext-slack`. Tau no longer embeds a
duplicate. Nix packages and native release archives include the Markdown under
`share/tau-ext-slack/skills/`. Preserve that layout when installing an archive.
A bare copied executable or `cargo install` without matching assets keeps bridge
behavior but contributes no skill. The enabled extension publishes the guide
through session discovery for new and restored sessions. Tau advertises its
description lazily as extension data; loading it grants no tools or Slack access.
Disabled or absent Slack extensions do not contribute the guide. Keep immutable
package assets available while existing agents reference them; their inventories
do not hot-reload on reconnect.

The separately maintained `std-telegram` instance is disabled by default. Tau
does not bundle its source or executables. Install the Tau flake's
`tau-ext-telegram` package, ensure the executable is available through `PATH`,
and then enable the instance. Tau launches it through the normal supervised
stdio extension route. The umbrella also exports `tau-telegram-gateway`;
operators must install and supervise that daemon separately when using
gateway-client mode. The
[standalone project](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az3sPdSePnxtBvP9pTLwUwVgpMU68r)
owns its source and detailed setup documentation. Its Cargo README installation
instructions remain conditional on a future registry publication.

Tau retains the `std-telegram` name, role, configuration, managed-secret
delivery, per-instance Session-scope desired-registration state, checkpoint
locations, publisher identity, tool prefixing, network policy, and stdio
supervision semantics. Running a separate executable does not widen Telegram
sender, chat, registration, reply, gateway endpoint, or gateway-client access
authority. The standalone project owns detailed setup, migration, security,
gateway, testing, and troubleshooting documentation.
The pinned executable speaks Tau protocol 30.0 using exact registry SDK 0.72.0.
The separate authenticated gateway protocol remains 0. Telegram's
`gateway_fixed_chat_send` mode uses an already-declared gateway client secret
and the gateway's fixed chat to provide send-only access to an exact agent
allowlist without receiving or polling.

`std-utils` enables its best-effort `papercut` reporter by default; an instance
can opt out with `papercut.enable: false`. See the
[std-utils README](../crates/tau-ext-utils/README.md) for its exact JSONL
record, per-instance User-storage location, limits, privacy, retention, and
inspection contract. Agents use the opt-in harness history tools to triage
reports. For operators and scripts outside the harness, `tau dev papercut list
[--markdown]` inspects the normal instance's active records and prints their
generation. `tau dev papercut clear --expected-generation GENERATION` preserves
that snapshot in a numbered archive only if the generation still matches.
The model-visible tool is conditional: agents use it only for an incidental
Tau harness, tooling, environment, confusing, or suspicious problem, never
merely to state that no problem occurred.

User shell commands require `!instance command` or `!!instance command`; no
default executor is inferred. The configured extension owns execution,
cancellation, discovery, and running snapshots via transient opaque custom
events. Both shortcuts show output in the UI. After `!!` finishes, the extension
also requests an attributed context append and opts it into activation. The
committed append wakes the selected agent. If the UI loses the acceptance reply,
the outcome remains unconfirmed and the UI does not retry execution.

Configured extensions can hold generic background activity with
`extension.activity_lease_request` (`acquire`/`release`) and observe the live,
harness-attributed `extension.activity_lease_result`. Wait for `Acquired` before
starting effects. IDs are opaque, nonempty, at most 256 UTF-8 bytes, and scoped to
the current connection incarnation. Duplicate acquisition is idempotent; release
retires the ID. Each connection allows 256 active holds and 4096 total operation
IDs; a fresh operation must use a fresh ID. These transient holds prevent only
idle shutdown, not explicit shutdown or crashes. Disconnect clears them; UI
detach does not. There is no expiry or heartbeat, so an unreleased hold can keep
the session alive indefinitely. See
[the activity ownership contract](../specs/SPEC-extension-activity-leases.md).
The shell extension acquires the lease before accepting the command. For `!`,
it releases the lease after publishing the terminal; for `!!`, it waits for the
append outcome. The harness does not interpret the command.

`Path` and `PathFuzzy` completion use extension-host filesystem enumeration at
the instance's remembered cwd, not local terminal paths or the namespace of an
arbitrary shell wrapper. Named bang commands query only that instance; ordinary
prompt paths merge labeled results. See
[the endpoint contract](../specs/SPEC-extension-owned-shell-interaction.md) and
[generic passive append API](../specs/SPEC-passive-extension-context.md).

On Linux, Android and macOS, agent shell tools and user `!` and `!!` commands
use a terminal sized at 120 columns by 40 rows for direct stdout. On other
platforms, direct stdout uses a pipe. The terminal lets tools such as ripgrep
format output for a limited display. Stderr uses a separate pipe, and reads
from stdin return EOF. For machine output, redirect stdout or use `| cat`.
A pipeline can mask the upstream exit status.

To keep interactive terminal preferences out of captured output, core-shell
sets `TERM=dumb`, `NO_COLOR=1` and `CLICOLOR=0` and clears inherited size and
color overrides (`COLUMNS`, `LINES`, `COLORTERM`,
`CLICOLOR_FORCE`, `FORCE_COLOR` and `CARGO_TERM_COLOR`) before applying
`config.shell.extra_env`. Use that setting to supply your own values.

By default, core-shell clears inherited `LESS` and sets `MANPAGER` and
`BAT_PAGER` to `cat` before applying `config.shell.extra_env`. After applying
that configuration, it sets `PAGER`,
`GIT_PAGER`, `GH_PAGER`, `JJ_PAGER`, `SYSTEMD_PAGER` and `NEXTEST_PAGER` to
`cat`. Set `config.shell.non_interactive_pager: false` to disable the pager
policy. This leaves the terminal defaults and standard streams unchanged:

```yaml
extensions:
  core-shell:
    config:
      shell:
        non_interactive_pager: false
        extra_env:
          PAGER: less
```

If Tau cannot allocate a stdout terminal, it falls back to a pipe.

The protected `cat` command must resolve through the child's effective `PATH`;
an environment without `cat` fails normally with a shell “not found” error.
These settings apply at spawn. Shell startup files and inline assignments can
change them, and programs can ignore them. Use `--no-pager` with older
nextest versions.

Core-shell can also apply an optional best-effort command guardrail:

```yaml
extensions:
  core-shell:
    config:
      shell:
        allowlist:
          - workdir: /srv/project/**
            command: cargo *
            description: Run cargo with the approved read-only arguments.
          - workdir: /srv/project
            command: jj status
          - workdir: /srv/project/**
            command_regex: 'jj (?:log|show [a-z]{6,32})'
            description: Use jj log or jj show followed by a change ID.
```

Omitting `allowlist` preserves unrestricted execution; `allowlist: []` denies
every covered command. Each rule requires `workdir` plus exactly one command
matcher: existing `command` is a glob, while `command_regex` is a Rust regular
expression. One rule must match both the canonical absolute effective workdir and
the raw submitted shell-language command. Both matcher kinds are whole-string and
case-sensitive. Regexes use absolute implicit anchors, so authors should not add
`^...$`; matching includes newlines in the submitted command. Use a YAML
single-quoted scalar for regexes containing backslashes. Inline case-insensitive
regex flags are rejected.

Workdir `*` stays within one path component while `**` crosses components.
Command globs retain globset grammar and treat separators and newlines as ordinary
characters. Regular expressions use Rust's non-backtracking `regex` engine, which
rejects look-around and backreferences. Each allowlist has at most 32 rules, each
workdir or command pattern has at most 2,048 authored UTF-8 bytes, and each
compiled glob or regex matcher has a 262,144-byte bound. Configuration rejects
invalid patterns, both/neither matcher fields, and each limit with a stable error.
Each rule may also have a `description` of at most 1,024 authored UTF-8 bytes.
Tau retains this trusted operator text exactly and shows it in model guidance and
denial diagnostics; it never changes authorization. Descriptions are disclosed,
so do not put secrets in them.

The model tool `bash` runs `bash -c` by default. Install Bash on the shell
host's PATH. `exec_command` and user commands still default to `sh -c`.
An explicit `config.shell.command` overrides all three without changing tool
names. The wrapper in `config.shell.prefix` precedes the interpreter.

The same rules cover model `bash`, ChatGPT-facing `exec_command`, and user
`!`/`!!` before process spawn. A denial shows the configured
typed command matcher and workdir pair, plus its optional description, so the
agent can choose a permitted invocation. Generated denial text never includes
the submitted denied command. Do not place secrets in a pattern or description:
denials deliberately disclose the configured text. Matching
does not inspect shell syntax, the configured shell or wrapper prefix,
environment, `PATH`, or resolved executables; fixed internal subprocesses such
as `grep`'s `rg` are excluded. This is a best-effort guardrail, not a sandbox or
security boundary.

Tau adds an allowlist section to the system prompt only if you configure
`allowlist` and the shell instance's commands are available directly or through
the `exec` catalog. The heading lists the instance's reachable command aliases.
Tau shows the effective selector pairs (`command_glob` or `command_regex`, paired
with `workdir`) and any descriptions. Both selectors in a pair must match. Tau
sorts and deduplicates complete entries for display and evaluates the authored
rules as configured.
An explicit empty list appears as `none (all shell commands are denied)`.
Omit `allowlist` to leave out the section. Shell workdir guidance is independent.
Tau uses JSON escapes in selector strings, including `\u007b` and `\u007d` for
braces, to keep patterns literal in the prompt.

Configured extension processes are trusted local executables with the user's OS
authority. Tau limits their protocol authority and injects only declared
Tau-managed secrets, but it does not make them an operating-system sandbox. See
[SECURITY.md](../SECURITY.md) before enabling or replacing an extension.

## Configuration layers

Built-in defaults load first, followed by `harness.yaml`, lexically sorted
`harness.d/*.yaml` or `*.yml` drop-ins, selected profiles, and ordered
command-line overrides. `--profile NAME[,NAME...]` wins over
`TAU_PROFILE=NAME[,NAME...]`; when neither selects a name, top-level
`default_profile: NAME` selects one fallback profile. Omit `default_profile`,
or set it to `null`, to load only base layers. Named profiles do not inherit
the fallback profile. Its surrounding ASCII spaces/tabs are ignored, but it
cannot use comma-separated syntax. A comma-separated selection patches the accumulated configuration
left-to-right, so `--profile xyz,foo` applies `xyz` then `foo`; repeated names
also apply repeatedly. ASCII spaces and tabs around names are ignored, while
empty or whitespace-only segments and unknown names fail startup. A profile can
change the global `tau_state_access` default plus `enable` and arbitrary `config` for a
base-configured or built-in extension, and CLI overrides still win:

```yaml
default_profile: focused

profiles:
  focused:
    extensions:
      std-pim:
        enable: false
      core-shell:
        config:
          shell:
            allowlist:
              - workdir: /srv/project/**
                command: cargo *
```

Extension config maps merge recursively across layers. Arrays, scalars, nested
nulls, and type mismatches replace lower-precedence values; there is no deletion
sentinel. A top-level extension `config: null` keeps its historical absent/no-op
meaning.

Repeat `--harness-config=KEY=VALUE` to make a one-launch override:

```console
$ tau --harness-config=extensions.core-shell.cwd=/srv/project
```

Values are parsed as YAML. Quote a value when a string could otherwise be
interpreted as a boolean, number, `null`, list, or map. These startup settings
cannot be applied when merely attaching to an existing harness.

Tau validates and normalizes every startup layer before launching configured
processes. A missing optional user file keeps the built-in layer, but an existing
unreadable or malformed file, conflicting alias, invalid target, or malformed
override stops startup with its source context. One accepted snapshot supplies
extension commands, provider and secret inputs, roles, tool policy, retention,
and prompt settings for that process; Tau does not reread individual settings or
silently replace them with built-ins while the harness runs.

Service and container launchers can additively enable configured extensions
with a comma-separated, case-sensitive list:

```console
$ TAU_ENABLE_EXTENSIONS=std-pim,std-xmpp tau
```

The variable accepts names only, not arguments or credentials. Ordered CLI
extension overrides are applied after it, so an explicit CLI disable still
wins. Use one joined environment value rather than repeated keys.

## Extension logs

Each supervised extension writes stderr to
`~/.local/state/tau/sessions/<session-id>/logs/<instance>.log`. When `TAU_LOG`
is absent or invalid, Tau's built-in component processes enable `info` for
their own first-party target and use `warn` as the global fallback. Custom
extension processes own their subscriber and fallback policy. The built-in
policy keeps low-frequency configuration, connection, and durable-completion
records visible without enabling dependency `info` logs.

An explicit valid `TAU_LOG` is a complete replacement and is inherited unchanged:

```console
TAU_LOG=warn tau
TAU_LOG='xmpp=debug,warn' tau
```

Debug and trace records can contain private identifiers, queries, paths, or
script-authored text. Extension stderr is stored unredacted and follows
whole-session retention; it is not covered by the shorter debug-diagnostic
cleanup. Dependency warnings can also contain public identifiers or filesystem
paths, so treat the entire file as private. `tau attach` starts only a new UI,
so its environment cannot change
the filter of an already-running harness or extension. Restart or resume the
harness with the desired filter instead.

`tau serve --mirror-extension-stderr` additionally copies child stderr to the
serve process's inherited stderr as escaped, bounded, generation- and
PID-attributed records. It is default-off, best-effort, and never replaces or
changes the private file. A full internal queue drops mirror records and later
reports bounded record/raw-byte counts; a stderr sink failure disables the
process-wide mirror while raw files continue. Attach/close file markers,
extension stdout and protocol, events, journals, debug JSONL, provider captures,
and Configure payloads are never mirrored.

The worker uses an independent duplicate of inherited stderr when available.
Any mirror setup failure, including descriptor duplication or worker-thread
creation, disables only the mirror. Mirror traffic still shares the underlying
fd-2 sink capacity, and ordinary harness tracing keeps its existing synchronous
behavior.

Each mirror record has exactly this single-line shape and one trailing LF:

```text
tau: extension stderr: extension=<validated-name> generation=<u32> pid=<u32> boundary=<line|chunk|eof|dropped> message="<escaped-message>"
```

Framing splits only on byte LF and omits that LF from `message`. An exact
4096-byte payload followed by LF is one `line`. Longer logical lines emit one or
more `chunk` records and then a final `line`; an unterminated suffix ends with
`eof`, including an empty `eof` after a final full chunk. Ordinary fragments
contain at most 4096 raw payload bytes plus at most three lookahead bytes needed
to avoid splitting valid UTF-8. The canonical escaping is `\\`, `\"`, `\t`,
and `\r`; invalid bytes, C0/C1 controls, DEL, and ESC use uppercase `\xHH`;
U+2028, U+2029, U+061C, U+200E/U+200F, U+202A–U+202E, and U+2066–U+2069 use
uppercase-codepoint `\u{...}`. Other printable valid Unicode is preserved.

Queue saturation drops mirror records only. Each affected child logger retains
saturating dropped-record and original raw-byte counts. When admission resumes,
one `boundary=dropped` record with
`message="records=<count> raw_bytes=<count>"` precedes its later content.
Ordering is preserved only within one `(extension,generation)` logger;
cross-extension and cross-generation order is scheduler-dependent. Generation
and PID distinguish an old same-name child whose stderr remains open while its
replacement runs. File attach/close markers never enter the mirror.

This option does not apply `TAU_LOG` again: the child remains the sole producer
filter. Arbitrary custom extension stderr is mirrored once and is **unredacted**.
Journal readers are commonly a wider audience than readers of Tau's private
state, so enable it only when that audience may see the complete custom stderr
stream. Journald may independently suppress records.

## Failure and naming behavior

`enable` answers whether an extension should run. For an enabled extension,
`require` answers whether its initialization is startup-critical. Optional
extensions that fail to initialize are skipped or disabled and reported with a
mandatory notice; this is availability policy, not sandboxing.

Extension names must be nonempty and contain only ASCII letters, digits, `_`,
and `-`. Final internal tool names are unique across live connections. Duplicate
model-visible aliases are allowed only when policy keeps them out of the same
effective prompt; a `tool_prefix` is the normal way to avoid both kinds of
collision for multiple tool-producing instances.

Extension-specific `config` and secret requirements belong to each component's
README. Current configuration layering is recorded in
[ARCH-tau-config](../crates/tau-config/specs/ARCH-tau-config.md); lifecycle,
optional-startup, and protocol boundaries are specified in
[SPEC-tau-harness-extension-lifecycle](../crates/tau-harness/specs/SPEC-tau-harness-extension-lifecycle.md).

Model-facing generic user-payload framing follows [SPEC-context-output-formatting](../crates/tau-harness/specs/SPEC-context-output-formatting.md#registered-injected-context-envelopes); payload-local XML-like tags do not establish Tau provenance.
