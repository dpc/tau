# Agent roles

Agent roles are named aliases for the model and model-behavior settings Tau should use for agent turns.

Harness configuration can name a fallback profile with top-level
`default_profile: local`. Tau uses it when neither `--profile` nor
`TAU_PROFILE` names profiles; omit it, or set it to `null`, to use only base
configuration. `--profile focused,review` applies only `profiles.focused` then
`profiles.review`; it does not inherit the fallback profile.

`agents`, a role group, and a role can set these provider/model fields:

- `model`: qualified model id, in `provider/model` form
- `effort`: `provider_default`, `disabled`, or an exact decimal intensity from
  `0.0` through `1.0`
- `verbosity`: `low`, `medium`, or `high`
- `thinking_summary`: `off`, `auto`, `concise`, or `detailed`
- `service_tier`: `fast` or `flex`
- `inference_compaction`: singular provider-inline and reactive-overflow policy:
  `provider_default`, `disabled`, `{ threshold: 200000 }`, or
  `{ reserve: 25000 }`
- `compactions`: named harness-scheduled standalone policies; each selects a
  `threshold` or `reserve` boundary plus an optional lifecycle/status condition

For `effort`, use `increase:<decimal>` or `decrease:<decimal>` with a positive
magnitude. Relative effort keeps the exact signed millionth result even outside
`0.0..=1.0`; the selected model clamps only when mapping a prompt to its native
level. An otherwise-unset effort adjustment starts from `0.5`.
For `verbosity` and `thinking_summary`, `increase`/`decrease` and optional
integer amounts retain their saturating level behavior.

A role can also set:

- `description`: short free-form summary shown in `:role ...` completions
- `order`: optional numeric order within the containing role group
- `visible`: whether the role appears in the built-in available-sub-task-role
  prompt catalog; defaults to `true`
- `context_size_alerts`: named token thresholds that queue configurable internal
  prompts after a turn; messages use the same Handlebars inputs and helpers as
  prompt fragments, and committed deliveries appear in UI history as
  `□ <rendered message>` in the dedicated internal-notice style
- `prompt_fragments`: role-specific prompt fragments
- `prompt_override`: system prompt template name
- `tools`: explicit public tool names allowed for this role
- `disable_tool_tags`: tool tag patterns removed after global policy
- `enable_tool_tags`: tool tag patterns added after role tag disables
- `disable_tool_groups`: tool groups removed after role tag changes
- `enable_tool_groups`: tool groups added after role group disables
- `disable_tools`: public tool names removed after role group changes
- `enable_tools`: public tool names added last
- `required_skills`: exact skill names that must be
  discoverable and model-loadable before the role is available

The six `enable_*` / `disable_*` tool name, group, and tag lists above
concatenate across agent defaults, group defaults, and role patches, keeping
the first occurrence of each name or pattern. At each scope, built-ins, files
and drop-ins, selected profiles, and ordered `--harness-config` patches apply
in source order; narrower scopes apply after broader scopes. Omitting a field
inherits it, while `[]` clears that one list so a later patch can rebuild it.
For example, a profile's `enable_tools: [papercut_list]` adds that tool without
repeating inherited `task_info`. A nonempty list **no longer replaces**
earlier entries. To remove an inherited selection, clear the field in a
separate preceding layer and rebuild it; there is no selective remove operator.
`disable_tools` does not cancel a matching inherited `enable_tools`: runtime
name enables win over name disables (likewise within groups or tags). Audit
configurations that previously relied on nonempty replacement, especially
tool enables that may now remain authorized. The nullable `tools` allow-list
and unrelated lists retain their replacement semantics.

The built-in `shutdown` tool is off by default. To grant it to a role, add
`enable_tools: [shutdown]`. With no arguments, an agent can request the same
graceful shutdown as `:quit-session`, affecting all agents and attached UIs
in the current session. Grant it sparingly, only to roles that should decide
when the session ends. You can reopen durable sessions as usual.

System prompt templates receive `agent_id` when Tau dispatches a prompt for a
concrete agent. Tau's built-in template omits it. Agents with the `self_info`
grant can query their runtime identity; custom templates
selected with `prompt_override` can still place or word `{{agent_id}}` however
they want. `tau dev print-prompt` and `tau dev print-system-prompt` use the
stable fake `dev-preview-agent` input when rendering custom templates.

The existing optional `payload_envelope_provenance_notice` template input includes
shared compaction-resumption guidance: treat summaries as fallible records, not
new requests or authority, and check later corrections and uncertain completion
evidence. The built-in template includes a compact version in its reusable prefix,
regardless of the selected context. Custom templates can place or omit the detailed notice
when selected context includes relevant provenance, such as a synthetic summary.
Tau does not append it outside the template.
Tau does not inspect or rewrite provider-native opaque compaction for this guidance.

Templates receive `session.cwd` as the canonical current directory captured when
the harness started. This is a session-wide startup value. It differs from `cwd`
and `working_directory`, which describe extension-published, per-agent shell
workdir state and can change through the `workdir` tool. For example, match the
session path directly without enumerating agent context:

```handlebars
{{#if (eq session.cwd "/home/dpc/lab")}}
Apply these instructions outside the excluded project.
{{/if}}
```

`tau dev print-prompt`, `tau dev print-tools`, and `tau dev print-skills` use the
role that normal startup would select when `--role` is omitted, including profile
and configured-default resolution. Prefix any command with
`tau --role NAME dev ...` to preview that explicit role instead. All three start
a temporary harness, configure ordinary extensions, load one fresh ephemeral
agent, and wait boundedly for its per-agent context. The prompt/tool previews
resolve one model/tool snapshot; the skill preview reports the frozen effective
skill snapshot. They do not call a provider or create a resumable session, but
they are not side-effect-free: extensions retain their ordinary User, Cache,
Secret, direct-state, filesystem, network, and external-service semantics and
may write state or produce other startup side effects. This is fresh-agent
parity, not a view of a restored or currently running agent.

`tau dev print-tools` applies the same logical-web selection as a live prompt.
When the exact route selects provider-hosted search, the JSON entry uses
`"name": "web_search"` and `"execution": "provider_native"` rather than
claiming that an ordinary Tau function is present. If exact model capability
metadata is unavailable, the command prints its provisional ordinary surface
and emits a warning that provider-native replacement could not be resolved.

Templates also receive sparse, deterministic runtime capabilities:

```handlebars
{{#if (tool_available capabilities.tools "web_search")}}Use web search.{{/if}}
{{#if (extension_enabled capabilities.extensions "std-pim")}}PIM is enabled.{{/if}}
{{#if (extension_active capabilities.extensions "std-pim")}}PIM is ready.{{/if}}
```

`capabilities.tools.available` contains only sorted model-visible tool names
authorized for the concrete agent, role, model, provider tool types, and turn.
`capabilities.extensions.enabled` includes final startup-enabled names even when
an optional extension failed to start; `active` contains only Ready runtimes.
A valid absent name returns false. Invalid names, argument types/arity, missing
structured paths, unknown selected templates, and render failures are errors.
Each new turn uses current state; role previews use the role-resolved model.

`agents.prompt_fragments` in `harness.yaml` apply to every role in every
role group. Use them for global style, policy, or run-wide instructions that
should not be duplicated under each group or role:

```yaml
agents:
  prompt_fragments:
    - name: user.short-plain-style
      priority: 65
      text: Keep answers short and plain, using only simple words.
```

Use `textFile` instead of `text` to keep a fragment template in a separate
UTF-8 file:

```yaml
agents:
  prompt_fragments:
    - name: user.long-policy
      priority: 65
      textFile: prompt-fragments/long-policy.hbs
```

`text` and `textFile` are mutually exclusive. Absolute paths are used directly;
relative paths start at Tau's config directory (the directory containing
`harness.yaml`), not the process working directory or the `harness.d` directory.
Tau reads selected file-backed fragments during configuration loading and fails
startup if a file cannot be read as UTF-8. Fragments on disabled roles are still
loaded, while files referenced only by unselected profiles are not. The loaded
text follows the same Handlebars rendering, layering, and full-fragment
de-duplication rules as inline `text`.

Use the same top-level `agents` scope for model defaults shared by every role.
`agents.enable` defaults to `true`; set it to `false` to disable every role,
then use a group or role `enable: true` override to retain the roles you need.
`agents.visible` also defaults to `true` and inherits through groups and roles.
Set it to `false` to omit roles from the built-in catalog shown to agents with
`agent_start`; a narrower `visible: true` overrides that default. Visibility
only affects this prompt catalog. Hidden roles remain selectable, explicitly
callable through `agent_start`, and present in authorization, diagnostics, UI,
and other role lists.
Tau retains source order within each scope, but resolves scopes globally: all
`agents` settings apply first, then all role-group settings, then all role
settings. A role setting therefore overrides a group setting even when the
group setting comes from a later drop-in, selected profile, or
`--harness-config` layer:

```yaml
agents:
  model: chatgpt/gpt-5.3-codex
  effort: 0.5
  role_groups:
    review:
      effort: 0.75
      roles:
        reviewer:
          effort: 0.9
```

The same global fragment path is available to one-shot harness config overrides,
for example `--harness-config 'agents.prompt_fragments=[{ name: "run.policy", priority:
65, text: "Follow the run policy." }]'`.

## Provider and model aliases

Use aliases to keep stable names in roles while a profile, environment variable,
or launch selects a different provider account or exact model:

```yaml
aliases:
  providers:
    subscription: codex-work
  models:
    current: gpt-5.5
agents:
  model: subscription/current
```

After role and profile merging, Tau retains `subscription/gpt-5.5` and resolves
the provider to `codex-work` for each loaded agent context.
Aliases may chain; an identity mapping such as `subscription: subscription`
stops resolution and restores the literal name. Other cycles fail startup.
Model aliases match the entire suffix after the first `/`, so
`openrouter/sonnet` can map `sonnet` to `anthropic/claude-sonnet-4`.

Profiles may override either map. For one launch, JSON-object environment
variables apply after config (`TAU_PROVIDER_ALIASES='{"subscription":"codex-work"}'`
and `TAU_MODEL_ALIASES='{"current":"gpt-5.5"}'`), then repeatable
`--provider-alias subscription=codex-personal` and
`--model-alias current=gpt-5.6` flags apply last.

For example, a profile can switch the stable account name without duplicating
role definitions:

```yaml
profiles:
  personal:
    aliases:
      providers:
        subscription: codex-personal
  work:
    aliases:
      providers:
        subscription: codex-work
```

`tau --profile work` then resolves every static `subscription/...` role model
through the `codex-work` provider profile.

Provider aliases also work in `:model` and `:role ... model`; completion suggests
both aliases and raw providers. Model suffix aliases still apply only to startup
role configuration. The daemon's alias definitions remain fixed until restart.
Each loaded context keeps its concrete provider until a successful compaction
or an explicit operator selection changes it. New agents select independently,
using the existing remaining-quota rule for multi-target aliases. Historical
provider events and recovery checkpoints continue to record concrete models,
not alias preferences. A cold load may select again, as before.

## Configuration profiles

Use `profiles` for named, opt-in role adjustments without replacing normal base
configuration. `tau --profile focused,review` selects profiles in that exact
order; `TAU_PROFILE=focused,review` does the same when the flag is absent.
ASCII spaces and tabs around names are ignored, but empty or whitespace-only
segments and unknown names fail startup. Repeated names are applied repeatedly.
Otherwise,
`default_profile: focused` selects one fallback; omit it or set it to `null`
to source no profile. Its surrounding ASCII spaces/tabs are ignored, but it
cannot use comma-separated syntax. Selected profiles load after
`harness.yaml` and `harness.d` files, but before
`--harness-config` and role CLI overrides, so a relative profile setting uses the
accumulated base and earlier profiles as its starting point:

```yaml
agents:
  effort: 0.25

profiles:
  focused:
    agents:
      effort: "increase:0.25"
      role_groups:
        review:
          roles:
            reviewer:
              verbosity: high
```

Profiles support the global `tau_state_access` default,
agent defaults including `agents.enable`, global role metadata, role groups,
role patches, and extension `enable` and arbitrary `config` patches. A profile
can designate a main role it creates or enables. Main validation runs after all
selected profiles and final CLI layers establish the enabled role set. Extension
config maps merge recursively; arrays, scalars, nested nulls, and type
mismatches replace, while top-level `config: null` remains absent/no-op.
Profiles do not expose per-instance outer extension fields or unrelated harness
settings; keep those in base files or use a normal command-line override.

Set `codemode` in a profile to choose how agents call tools. For routine use,
choose standard tools (`false`, the default) or exclusive code mode (`true`).
Use `hybrid` to test or experiment with Python `exec` alongside standard tools.
Hybrid adds both sets of instructions to the prompt, and agents tend to favor
one interface.

With `true`, agents can call `exec` and native controls (`wait`, `compact`,
`agent_compact`, and `shutdown`) directly if the role grants them.
They can also call provider-hosted search directly if web policy selects it.
Agents use the Python catalog for other eligible tools. For `hybrid` or `true`,
add `exec` to `enable_tools` for each role that needs it.

Any `codemode` value in a profile replaces the entire policy, whether it is a
scalar or an ordered list. Omit `codemode` to inherit the policy. For a list,
Tau uses the first rule that matches the resolved `provider/model`. See
[Restricted Python tool](codemode.md) for examples and role setup.

Profiles also support `tool_policy.canonical_main_only`, an add-only list of
exact final registered internal tool names, not model-visible aliases. Tau first
resolves the ordinary global/CLI list, then adds names from every selected raw
profile layer in selection/source order, keeping the first occurrence of each
name. Omission, `[]`, later profiles, and CLI `[]` cannot remove profile
restrictions. Unselected profiles add nothing. Tau rejects other tool-policy
fields in profiles.

For a self-contained integration profile, define the extension globally with
`enable: false`, then enable it and restrict its tools in the profile:

```yaml
extensions:
  manager-bridge:
    enable: false
    command: [my-bridge]
profiles:
  manager:
    extensions:
      manager-bridge:
        enable: true
    tool_policy:
      canonical_main_only: [bridge_register, bridge_send]
```

Use the integration's final internal tool names. Tau applies these restrictions
to both manual profile selection and service startup; they neither enable tools
nor grant authority. Only the committed, available canonical main can
use restricted tools, regardless of a worker's role.

`tau component harness` runs in the current process, so it cannot apply
`--profile`; its normal base-configured `default_profile` still applies, and
set `TAU_PROFILE` before launching it to override that fallback. Normal
`tau --profile NAME[,NAME...]` startup and render commands forward the resolved selection
to their spawned harness daemon.

Roles live in `harness.yaml` under globally unique `agents.role_groups`. Each group has a `roles` map, plus optional role fields such as `prompt_fragments` that apply as defaults to every role in the group. For ordinary startup, Tau uses an explicit startup role when supplied; otherwise it selects the effective main role (the lowest `main_priority`). With no main role configured, Tau falls back to the first role in `agents.role_groups` order. Within a group, role cycling sorts by `order` first and role name second; roles without `order` sort after ordered roles by name.

Tau uses the same default for headless `tau serve` bootstrap and developer previews. You can override it with `TAU_STARTUP_ROLE` or CLI `--role`; the CLI flag takes precedence. Tau applies profiles and configuration overlays before selecting the effective main role. Winning priority ties remain configuration errors, even with explicit `--role`.

Migration: if an existing launcher relied on group ordering despite a configured main role, pass `tau --role ROLE serve ...` (or `tau --role ROLE ...` for other commands) to retain that ordinary role. Selecting the main role does not make an ordinary or bootstrap agent the canonical session main. Tau keeps saved agents' roles and existing main bindings, and does not rerun an already-admitted bootstrap ID.

Named context-size alerts can be set globally, on a role group, or on one role.
Their fields merge from broad to specific scope, so a role can customize or
disable an inherited alert. `enable` defaults to `true`. The default `message`
is “Context usage has crossed the configured alert threshold.”
Each new alert needs a positive `threshold`. If you set `message`, it cannot be
empty:

```yaml
agents:
  context_size_alerts:
    compact-soon:
      threshold: 160000
      when:
        at: after_response
        statuses: [working, waiting]
  role_groups:
    engineer:
      roles:
        reviewer:
          context_size_alerts:
            compact-soon:
              enable: false
```

Alert `message` values are strict Handlebars templates with the same variables
and helpers as prompt fragments. Tau renders them from the owning prompt's
role, skills, agent context, working directory, session directory, and
capability snapshot. A template error rejects prompt materialization before
provider dispatch. Whitespace-only output omits that alert for the prompt,
which allows role- or directory-conditional alerts. Plain messages render
unchanged:

```yaml
agents:
  context_size_alerts:
    compact-soon:
      threshold: 160000
      message: >-
        {{role.name}} is using {{session.cwd}}.
        Finish your current task, then note any open questions.
```

Named automatic-compaction policies use the same broad-to-specific named merge:

```yaml
agents:
  role_groups:
    engineer:
      roles:
        main:
          inference_compaction: disabled
          compactions:
            eager:
              reserve: 40000
              when:
                at: outer_turn_finished
                statuses: [done]
            fallback:
              threshold: provider_default
              when:
                at: before_inference
```

Tau supplies a built-in `default` policy at `before_inference` with
`threshold: context_limit_safe`. Additional named policies augment it rather
than shadowing it. Set `compactions.default.enable: false` to opt out.
`context_limit_safe`
resolves the adapter-published safe scheduling threshold;
`provider_default` selects the model's published standalone threshold.
An explicit `reserve: N` resolves against the selected provider-qualified
model as `input_token_limit - N`; `threshold` and `reserve` are mutually
exclusive. The input limit is `min(context_window, max_input_tokens)` when the
provider publishes the optional maximum and otherwise falls back to
`context_window`. `reserve: 0` selects the full input limit. A reserve equal to
that limit resolves to zero and therefore supplies no proactive scheduling
authority; a larger reserve fails prompt validation with an actionable
role/policy/model diagnostic.

Matching policies at one lifecycle point OR together and produce one
standalone compaction using the lowest resolved matching threshold. Omitted
`statuses` means any status; an empty list is invalid. If the frozen prompt did
not authorize status trailers, Tau treats an open turn as `working` and its
settled finish as `done` for policy matching only.

To leave time for follow-ups on the existing context, use an idle policy:

```yaml
agents:
  compactions:
    compact-after-done:
      threshold: 150000
      when: { at: idle, idle: 5 minutes, statuses: [done] }
```

Only `at: idle` accepts and requires `when.idle`. Set it to a positive whole
number of seconds, minutes, hours, days or weeks. You can abbreviate the units
as `s`, `m`, `h`, `d` or `w` (for example, `5m`). Set `idle: null` to clear an
inherited delay when switching to a checkpoint other than `idle`.

Tau starts one timer when it commits the outer-turn finish. The shortest
eligible delay sets the deadline. When Tau checks the timer, it uses the lowest
threshold among matching rules that are due. New work, a branch or model
change, another compaction, unloading or restarting cancels the timer. A later
finish can arm a new timer.

Compaction may reuse and extend the life of a provider cache, but cache hits
aren't guaranteed. The timer doesn't keep the session alive, and compaction can
incur provider costs even if you never return. Once compaction starts, Tau
applies the usual recovery rules. Idle compaction starts no ordinary inference.

For lazy task-boundary compaction, select `outer_turn_starting` instead of
`outer_turn_finished`. It runs only when admitted work will start a new outer
turn, before its first ordinary inference, never during same-turn tool or other
continuations. Nothing runs merely because the previous turn finished. Queued
messages folded into an active turn do not qualify; queued/coalesced work that
starts the next turn does. Optional `statuses: [done]` matches the last reported
work status, before the new inference; status remains runtime-only across reload.
If the prompt does not permit status trailers, this checkpoint matches `working`.

```yaml
agents:
  compactions:
    compact-after-done:
      threshold: 100000
      when:
        at: outer_turn_starting
        statuses: [done]
    compact-turn-end-any-status:
      threshold: 200000
      when:
        at: outer_turn_starting
    compact-context-limit:
      threshold: 250000
      when:
        at: before_inference
```

At a new turn, matching `outer_turn_starting` and `before_inference` policies
coalesce using the lowest threshold. The independent `before_inference` rules
remain eligible mid-turn. Successful standalone compaction proceeds directly
to its owned inference, without a second start-policy evaluation. Defaults and
the eager `outer_turn_finished` behavior remain unchanged.

When completed inference reports input usage strictly above the threshold, Tau
queues the message as an internal prompt after the current response and any tool
calls. When it reaches the agent, the UI history shows
`□ <configured message>` in the dedicated internal-notice style at that delivery
point, including after late attach or resume. Failed and compaction responses do
not fire alerts.
Alerts may instead select `outer_turn_finished`; a matching successful final
queues a fresh internal-prompt turn after the durable finish. Automatic
compaction at that point remains idle and non-activating.
During one running Tau daemon, each alert fires once until usage falls back to
or below its threshold or context accounting resets. Alert crossing and
queued-delivery state is advisory runtime state and is not reconstructed after
a restart; only a delivery that already committed remains in history. Alerts
only advise the model. If the message asks agents to use `compact`, grant the
tool to their roles or change the message.

### Optional session main

Give candidate roles a nonnegative main priority; lower numbers win:

```yaml
agents:
  role_groups:
    coordination:
      roles:
        coordinator:
          main_priority: 100
    bots:
      roles:
        project-bot:
          main_priority: 10
```

`main_priority` belongs only on a role, not agent/group defaults. After all
overlays, the enabled role with the lowest effective number wins. Zero is valid.
An absent or null effective value means no candidate. In an overlay, omission
keeps the earlier value, while explicit null clears it. Later layers replace a
role's value rather than adding to it or taking a minimum.
Ties at the winning minimum are configuration errors; every tied nonwinning
priority group gets a startup warning but does not prevent startup.
The example selects the bot when enabled and the coordinator otherwise.
An unavailable winning role fails rather than falling back.
Ordinary workers may reuse either role without becoming main. No designation
is required; old mainless sessions remain valid and resumable.

Creating or attaching to a session in the UI can request one main without a
prompt. Peer connections require an eligible, loaded main in each session.

Headless \`tau serve\` uses the session's bound main if one exists. Otherwise, it
creates main from the enabled role with the winning \`main_priority\`, without
starting inference. With no binding and no eligible role, serve starts without
main.

When serve requests main, it waits until main can receive authenticated
peer input before publishing the session claim or emitting the optional ready
JSON record. This requires no UI or journal flush. If main is unavailable,
startup fails. Peer authorization is unchanged.

When upgrading, delete the former \`create_main_on_serve\` key from
\`harness.yaml\` and any \`--harness-config\` overrides.

The harness binds its ID in session membership, preserving it across restart and
configuration changes. Creation alone does not start inference. Ordinary unload
cannot remove main, and the harness cannot replace it when unavailable. UI selection
stays local to each attachment: explicit selection or creation wins over delayed
main discovery.
Explicit `--role` starts ordinary work separately. Without an explicit startup
role, Tau uses the effective main role for ordinary startup and bootstrap, with
ordered role fallback in mainless configurations. These agents remain ordinary
workers; role selection does not bind canonical main identity. Explicit-role
stdin keeps its usual behavior.

The receiving session uses the authenticated sender to choose its main or a
delegated local worker. Tau ignores the obsolete
`inter_session.review_direct_messages` setting. See [agent messaging](agent-messaging.md).

#### Configuration migration

Remove `agents.default_role` and `inter_session.receiver` (including `role` and
`auto_start`); these retired keys now fail unknown-field validation. Put
`main_priority` on candidate roles instead. Main remains optional. The harness
normally creates it on demand. Ordinary startup defaults to the effective main
role, with role/group ordering as the mainless fallback. Use `--role` to
override that default. Profiles can replace or clear role priorities without
changing an existing main binding.
The unshipped boolean `main` role field is not accepted.
See [the migration handoff](main-agent-migration.md) for Nix-generated config
and shared SDK updates.

```json5
{
  agents: {
    effort: 0.5,
    role_groups: {
      engineer: {
        prompt_fragments: [
          { name: "engineer.workflow", priority: 66, text: "Focus on implementation details." },
        ],
        roles: {
          "engineer-junior": {
            order: 10,
            description: "Lower-reasoning engineer",
            effort: "decrease:0.15",
          },
          "engineer": {
            order: 20,
            description: "Balanced coding engineer",
            model: "chatgpt/gpt-5.3-codex",
            inference_compaction: { reserve: 25000 },
            compactions: { default: { reserve: 25000 } },
            tools: ["read", "grep"],
            enable_tool_groups: ["calendar", "email"],
            disable_tools: ["email_trash"],
            required_skills: ["project-review-process"],
          },
          "engineer-senior": {
            order: 30,
            description: "Higher-reasoning engineer",
            effort: "increase:0.15",
          },
          "old-role": {
            enable: false,
          },
        },
      },
      review: {
        roles: {
          "reviewer": {
            order: 10,
            prompt_fragments: [
              { name: "review.workflow", priority: 66, text: "Review changes carefully." },
            ],
          },
        },
      },
    },
  },
}
```

Missing provider/model fields use `agents` defaults first, then group defaults, then provider-published fallback knobs for the role's resolved model. `required_skills` from `agents`, groups, and roles are additive and de-duplicated. After startup skill discovery, Tau disables any role whose required skills cannot be found by exact name, are hidden from model-side skill loading, or cannot be read; this emits a mandatory `harness.config_error` notice and removes the role from selection and delegation. If the selected/default startup role is disabled this way, startup fails clearly instead of falling back to another role. Tools start from extension default enablement, then harness `tool_policy.rules` apply by provider/tool tags. Role overrides run afterward in broad-to-specific order: `disable_tool_tags`, `enable_tool_tags`, `disable_tool_groups`, `enable_tool_groups`, `disable_tools`, then `enable_tools`. `tools` remains an explicit role allow-list base when set. This order lets a role disable `shell:*` and keep `shell:workdir`, or disable a group and keep one named tool. When the successor fields are omitted, `inference_compaction` uses the provider default and the built-in named `compactions.default` policy uses the model's published standalone threshold. Set `enable: false` on a role in a higher-precedence config layer to remove it from the effective role list and role-group cycling after all layers merge.

Use the same registered tool groups to configure role access in traditional and
code mode: `agent` for `agent_start` and `agent_watch`, `agent_discovery` for
`agent_list`, and `agent_tracing` for trace tools. You can enable or disable each group
independently. Named tool overrides still take precedence.

Named role controls use the public, model-visible tool name. For example, use
`enable_tools: [generate_image]`; provider account names and extension backing
identifiers are not role configuration. Tau applies the role policy first, then
selects the eligible backing for the role's model using provider scope,
connection ownership, and the existing fixed priority. Same-tier ambiguity
still fails closed.

Configure global harness policy under `tool_policy`. Set `default_shell_tool_style` to `codex`, `edit`, or `replace` to choose the apply-patch, line-coordinate, or exact-text implementation. Missing, null, or whitespace-only values restore the model default.

- By default, generic models use only `bash` for file and command work in both traditional and code modes. The default omits separate tools for reading, editing, searching, listing and transferring blobs, as well as `workdir`. Configured locks and orchestration tools such as `wait` remain available.
- ChatGPT/Codex keeps `apply_patch` and `exec_command`.
- To restore the generic file tools, select `replace` or grant individual tools by name. A role that denies `shell` in `disable_tools` also denies the generic `bash` backing, even if another tool exposes `shell` as its public name. The same rule applies to prefixed `shell` names. Grants still resolve public names first.

Both non-Codex implementations are provider-visible as `edit`; public named enables and allow-lists retain the selected style rather than exposing their distinct backing identities. Rules under `tool_policy.rules` are keyed by stable rule name. Rules default to `enable: true`, can be disabled with `enable: false`, match when all `when.model_tags` patterns match the selected model, then run `disable_tool_tags` before `enable_tool_tags`. Rules sort by `priority` (default `0`, lower runs first) and then by rule name for ties. Tag patterns are exact (`shell:workdir`) or terminal prefix wildcards (`shell:*`, `shell:edit:*`). Built-in rule `builtin.chatgpt-shell` matches `shell:chatgpt`, disables `shell:*`, and re-enables `shell:edit:apply_patch`, `shell:exec:shell_command` (the tag for model-visible `exec_command`), `shell:workdir`, and `shell:lock`. It separately enables the provider-independent `blob:read:image` consumer. Image-producing tools remain independently gated by the exact provider route modalities. Rule names may contain dots; for CLI overrides, prefer the whole-map form such as `--harness-config 'tool_policy={rules: {builtin.chatgpt-shell: {enable: false}}}'` rather than dotted paths through the rule name.

Tau ships three engineer roles, none designated as main. `engineer` uses the
shared reasoning effort for general implementation. `engineer-junior` uses
less effort for straightforward work, and `engineer-senior` uses more for
demanding work. Both adjustments are relative to the shared `agents.effort`
setting. See the
[built-in harness configuration](../crates/tau-config/config/built-in.harness.yaml)
for the shipped settings.

For every role whose effective tool surface includes `agent_start`, Tau's
built-in global prompt fragment lists the available agent roles for
`agent_start`.
Tau omits the fragment from prompt template data when `agent_start` is
unavailable, including when role or model policy removes the tool.


## Selecting a role

Use `:role <role>`.

`:role` completion lists roles. Each completion description shows the currently
resolved model and non-tool role settings, and appends the configured role
`description` when present. It omits tool-policy fragments; complete tool
settings remain visible and editable through `:role <role> <setting>`
completion. `:new <role>` also completes roles; it clears the current agent
selection and makes the next prompt create a new agent with that role. Later
no-agent role selections such as `:role <role>` or role cycling supersede the
role named in `:new <role>`.

`:model <provider>/<model>` switches the model for the currently selected agent
without changing the role. After `:new`, when no current agent is selected yet,
`:model <provider>/<model>` stages a one-shot override for the next agent
created by the first prompt.

Use `:effort <provider_default|disabled|0.0..1.0>` to set a reasoning-effort
override for the selected agent, or `:effort reset` to return to its current
role effort. After `:new`, the same command stages a one-shot override for the
next created agent. It is hidden and rejected in the non-creating overview.
The agent override outranks runtime role effort, which in turn outranks the
normally resolved configuration defaults; provider/model mapping still selects
the effective native value. It applies to subsequently started prompts while
that agent remains loaded, including after suspend/resume, but never changes an
already-running prompt. It is runtime-only, like an agent model selection: a
daemon restart or cold reload returns to the persisted role and its
then-current effort. Concrete model parameters already persisted on prompt
facts remain unchanged.


## Editing roles

Use:

```text
:role <role> <delete|model|effort|verbosity|thinking-summary|service-tier|compaction-threshold|tools|enable-tool-groups|disable-tool-groups|enable-tools|disable-tools> [value]
```

Examples:

```text
:role engineer model chatgpt/gpt-5.3-codex
:role engineer-senior effort 0.9
:role engineer enable-tool-groups calendar,email
:role engineer disable-tools email_trash
:role temporary model anthropic/claude-sonnet-4-20250514
:role temporary delete
```

Use `reset` as the value to clear a field and return to its configured baseline.
Use `disabled` for explicit no-reasoning intent; `off` remains the explicit
disabled value for `thinking-summary`.

For `effort`, `increase:<decimal>` and `decrease:<decimal>` adjust the portable
requested intensity without clamping stored state. For `verbosity` and
`thinking-summary`, `increase`, `decrease`, and optional integer amounts adjust
and saturate the current value. Configuration resolves relative values broadly
from `agents` through the role group to the role before Tau stores the result.

The convenience command `:fast` mutates the currently selected role using the same role-update path.

The `<role>` argument completes existing roles, but any new name can be used to create a role for the current run. Add it to `agents.role_groups` if it should be available after restart.

`:role <role> delete` removes the runtime role override. It does not edit `agents.role_groups` from configuration; built-in or configured roles come back on the next harness start.

Runtime role changes are not persisted. Ordinary startup selection uses explicit `--role` and `agents.role_groups` order; normal UI demand uses optional main identity. Make durable role changes in `harness.yaml`.

The default system prompt renders fragments in section order: `harness`,
`tools`, `role`, `skill`, then `epilogue`. Within each section, lower `priority`
values come first. Agent config fragments default to `role` at every scope,
whether they come from built-in config, `harness.yaml`, or another user config.
If you used a priority of 100 or more to keep a config fragment outside the
reusable prefix, set `section: epilogue` to keep it there. Custom templates
control their own ordering.

## Compaction tool policy

To let agents in a role compact their own context, grant the tool by group or
exact name:

```yaml
enable_tool_groups: [compaction]
# or: enable_tools: [compact]
```

Cross-agent compaction is a separate opt-in:
`enable_tool_groups: [cross_agent_compaction]` or
`enable_tools: [agent_compact]`. It authorizes compaction of any other loaded
agent in the same session, independent of ancestry, watching, or messaging.

These tool grants do not affect the user's `:compact` command or automatic
compaction. `inference_compaction: disabled` disables only provider-inline
compaction and reactive-overflow recovery. Named `compactions` are independent.

## Runtime self information

Tau grants `self_info`, `timer`, and the `agent_tracing` tool group to roles in
the `coordinator` group. Tau does not create a coordinator role. For other roles,
grant `self_info` or `timer` with `enable_tools`, or grant `agent_tracing` with
`enable_tool_groups`. The `timer` grant governs model calls, not configured
timer presets.

`self_info({})` returns the calling agent's authoritative runtime metadata as
deterministic `key: value` lines. It accepts
no input fields and reports `agent_id`, `session_id`, `session_dir`, the exact
running-harness `tau` version/build, prompt-owned `model`, `effort_requested`,
`effort_effective`, `status`, and `status_task_name`. When available, it adds one
`context_usage` estimate from the latest model-qualified provider input count and
effective input capacity, active compaction thresholds or overflow recovery, and
quota usage for windows bound to the exact model. Context usage is the last
provider observation rather than a reconstruction of suffix growth after that
observation. Quota output includes reset seconds when known and adds pool/window
identity only when several applicable windows require disambiguation; it does not
infer billing limits or make a pacing policy decision. Before the first status
report, it shows `status: unreported` and `status_task_name: (none)`.
An unavailable session directory is also `(none)`.
The built-in prompt template omits agent identity; custom templates retain the
explicit `agent_id` input.

## Discovery tool opt-in

`session_list` and `agent_list` are independently disabled by default:

```yaml
enable_tool_groups:
  - session_discovery
  - agent_discovery
```

`session_list` returns only bounded, basename-redacted live sessions available
for inter-session messaging. `agent_list` returns a bounded
current-session-only snapshot of agent id, creation role/group,
`pending|idle|running|restored_unavailable|stopped`, and self status. Neither tool grants messaging, watching,
starting, or compaction authority.
