# std-utils

`std-utils` provides the normal `timer` and blob-backed `view_image` tools,
plus a default-enabled best-effort `papercut` reporter. `view_image(key)` verifies
one immutable original through Blob RPC, then applies the existing bounded
PNG/JPEG/WebP preparation profiles and returns one typed image tool result. It
does not grant filesystem or shell authority, and Blob reads do not renew
original retention age.

The reporter's model-visible guidance says: “Use this tool only if you
encounter an incidental Tau harness, tooling, environment, confusing, or suspicious
problem. Record one concise, best-effort report, then continue the primary task. Do
not call it merely to state that no problem occurred, and do not retry.”


## Wall-clock timers

Use `delay_seconds` for a one-shot tool timer. For fixed recurrence,
`interval_seconds` also sets the first delay unless you supply `delay_seconds`.
A daily timer uses an exact wall-clock time instead:

```json
{"action":"schedule","timer_id":"agenda","daily_time":"08:00","message":"prepare today's agenda"}
```

The default follows the running host's local timezone, including daylight-saving
changes. Set `"utc": true` to use UTC. A spring-forward date that has no requested
local time is skipped; a repeated fall-back time fires once at its earlier
occurrence. The first firing is strictly after scheduling. Downtime coalesces all
overdue occurrences into one wakeup with an exact count.

Tau reconstructs daily timers from the existing session replay facts. Restart
uses the host's then-current local configuration and rules. While local timers are
active, a running Tau process polls Jiff's system-timezone discovery on a
60-second monotonic cadence. Jiff caches system discovery for approximately five
minutes, so a changed host configuration can take that long to affect timers. A
refresh never replaces an already-due occurrence. A transient lookup failure
retains accepted restored timers for a later refresh.

Each timer has one daily time, so register separate timer IDs for separate times
and cancel or list them through the existing session-scoped actions.

For a weekly reminder, add a lowercase `weekday` to the same clock schedule:

```json
{"action":"schedule","timer_id":"weekly-review","weekday":"friday","daily_time":"16:30","message":"Review this week's outstanding work."}
```

This fires at 16:30 each Friday in the host's local timezone, not every 168
hours. It follows the same UTC option, daylight-saving rules, and missed-fire
coalescing as a daily timer.

Use `cron` to schedule a reminder at several times or on selected calendar dates:

```json
{"action":"schedule","timer_id":"queue-check","cron":"0 9,17 * * mon-fri","message":"Check the queue."}
```

This timer fires at 09:00 and 17:00 on weekdays. The five fields are minute (0–59),
hour (0–23), day of month (1–31), month (1–12), and day of week (0–7, with
both 0 and 7 meaning Sunday). Use `*`, comma-separated lists, inclusive ascending
ranges, or steps on `*` and ranges (`*/15`, `10-50/10`). Three-letter month and
weekday names are case-insensitive. If either day field starts with `*`, both
day fields must match. Otherwise, either day field can match. The minute, hour,
and month must match in both cases.

Cron uses the host's local timezone unless you set `utc: true`. It follows the
same daylight-saving and catch-up rules as daily timers. Use `list` to see the
expression and timezone. Use `cron` in place of `daily_time`, `weekday`, and
relative schedule fields. Supply just the five schedule fields, without a
command or an `@daily`-style alias.


## Timers from session configuration

Configured timers require the standard `std-utils` instance. Other utility
instances still run their own timers.

Add a `timers` map to `harness.yaml`. Each key is the ID used by the
main agent's normal `timer list` and `timer cancel` actions:

```yaml
timers:
  agenda:
    daily_time: '08:00'
    message: Prepare the daily agenda.
  weekly-review:
    weekday: friday
    daily_time: '16:30'
    message: Review outstanding work.
  queue-check:
    cron: '0 9,17 * * mon-fri'
    message: Check the queue.
  initial-check:
    delay_seconds: 300
    interval_seconds: 3600
    on_resume: false
    message: Check the queue.
```

To restrict a timer to a profile, put it under `profiles.<name>.timers`.
For example, add this to `harness.d/tau-zulip-bot.yaml`:

```yaml
profiles:
  tau-zulip-bot:
    timers:
      bot-queue-check:
        daily_time: '08:30'
        message: Check the bot queue.
```

This timer applies only to sessions that select `tau-zulip-bot`, for example
with `--profile tau-zulip-bot`. Top-level timers apply with or without a profile.
Tau merges timer fields by ID, so a profile can add a timer or override one
field of an inherited timer. Within each profile, later drop-ins win. Tau applies
multiple selected profiles left to right, then applies `--harness-config`
overrides last. Omitted fields inherit, including schedule fields. When switching
schedule types, set incompatible optional fields to `null`. For example, clear
`daily_time` and `weekday` when switching from weekly to `cron`. Tau validates
the merged timers.
The base timers must also be valid without profile or CLI overrides.

By default, Tau installs presets at session start and resume, replacing any
active timer with the same ID. Set `on_start: false`, `on_resume: false`,
or `replace: false` on an individual timer to opt out. A preserved timer
keeps its deadline. A relative timer's delay starts at the session boundary,
even if Tau creates the main agent later. Omit `interval_seconds` for a one-shot.

Daily, weekly, and cron schedules use local time unless you set `utc: true`.
If a scheduled occurrence fell after a recorded stop and at or before resume,
Tau sends one immediate reminder by default, rather than one per missed
occurrence. Set
`fire_if_missed: false` to start at the next occurrence after resume instead.
A stop recorded during shutdown can survive a later shutdown failure, and an
older stop can survive a failed removal followed by a crash. Missed wall-clock
reminders can therefore be best-effort, not exact across crashes.
If Tau cannot read and consume a stop, it skips
catch-up without blocking startup or guessing from last activity. If you cancel a
timer later in the session, Tau does not reinstall it when the extension reconnects.

## Disable papercuts

Papercuts are enabled by default for every agent using a configured `std-utils`
instance. Disable them with an explicit per-instance override:

```yaml
extensions:
  std-utils:
    config:
      papercut:
        enable: false
```

By default, Tau declares the model-visible `papercut` tool with one required
`report` string. The override above removes it. The normal global and role tool
policy still applies, so an explicit role allow-list or disable rule can also
hide it. The setting does not bypass that policy.

The separate history tools are **off by default**. Enable them for a
configured utility extension instance with:

```yaml
extensions:
  std-utils:
    config:
      papercut_history:
        enable: true
```

This only declares the history tools; it does not make them visible or callable
for any role. Grant the three exact names to the intended role, for example:

```yaml
agents:
  role_groups:
    coordinator:
      roles:
        coordinator:
          enable_tools: [papercut_list, papercut_read, papercut_archive]
```

Merge these settings into the existing role and instance configuration. Future
roles remain unable to use history without an explicit grant. The separate
`papercut_history` tool group may also be enabled deliberately; enabling the
ordinary `papercut` reporter group does not grant history access. Restrict the
instance opt-in to the intended sandbox: a role grant applies wherever that
configuration is loaded.

`papercut_list()` returns numbered metadata and an opaque snapshot `generation`.
Read one report with `papercut_read({"index":1,"expected_generation":"<generation>"})`.
Indices are one-based; a stale generation or invalid index fails rather than
selecting a different report. Read each listed report before archiving the snapshot
with `papercut_archive({"expected_generation":"<generation>"})`.
Archive preserves the whole active file in a numbered private archive, like
`tau dev papercut clear`; it never deletes reports or overwrites an archive.
Read and archive fail if the snapshot changes; list again before retrying.
The generation identifies bytes; it does not prove semantic review. Results are never
truncated to permit archival. Listing absent history returns an empty-snapshot
generation; archiving that still-absent snapshot is a no-op. Existing empty files
retain ordinary archival behavior. All tools use the authenticated extension
instance's User-scope storage and obey global and role tool policy.
When the harness is older than protocol 10.1 or does not advertise its
revision, all three tools return an explicit unsupported error without
sending a history request or interrupting other utility tools.


## Records

Each accepted call appends exactly one compact JSONL line to

```text
$XDG_STATE_HOME/tau/ext/<std-utils-instance>/papercuts.jsonl
```

This is `ExtensionDataScope::User`: the harness chooses the authenticated
configured instance directory. The normal `std-utils` instance therefore uses
`$XDG_STATE_HOME/tau/ext/std-utils/papercuts.jsonl`. `std-utils` owns only the
relative `papercuts.jsonl` filename and record content.

The stable v1 line schema is:

```json
{"schema":1,"agent_id":"engineer-abc","session_id":"20250101-...","timestamp_us":1735689600000000,"report":"tool output omitted a useful diagnostic"}
```

`agent_id` comes from harness-routed `tool.started`; `session_id` comes from
the current harness-authored `session.started`; neither comes from model
arguments. `timestamp_us` is the operation wall-clock Unix-microsecond time.

Inspect this configured instance's shared records in batches with standard JSONL
tools:

```sh
jq -c . "$XDG_STATE_HOME/tau/ext/std-utils/papercuts.jsonl"
jq -c 'select(.schema == 1)' "$XDG_STATE_HOME/tau/ext/std-utils/papercuts.jsonl"
```

Agents use the opt-in harness history tools. For operators and shell scripts
outside the harness, Tau provides commands for the normal `std-utils` instance:

```sh
tau dev papercut list
tau dev papercut list --markdown
tau dev papercut clear --expected-generation GENERATION
```

Each command accepts `--state-dir DIR`, which defaults to Tau's normal state
directory. Plain list output escapes control characters into one line per
report; Markdown retains report line boundaries inside a literal code block.
Both sort the same v1 records by timestamp, agent, session, and report. The
plain listing begins with `generation: GENERATION`; Markdown puts the same
generation at the end. Review the reports before passing that generation to
`clear`, using the same state directory. The generation represents the exact
active file bytes, not the rendered listing.

`clear` takes the reporter's existing per-instance extension-directory lock,
validates the active JSONL file and atomically renames it only if its generation
matches the supplied value. If it changed, `clear` fails without archiving;
list and review the current snapshot before retrying. On success, `clear`
reports the number of records removed from the active listing and the preserved
archive path. Archives use the first unused
`papercuts.archive-NNNNNNNNNNNNNNNN.jsonl` name. An append that completes after
listing but before clear acquires the lock invalidates the generation; an append
after the archive creates a new active file. Clearing absent history with the
current empty generation succeeds with a zero count and does not create storage
or an archive. An existing zero-byte file is preserved in an archive.

## Limits and behavior

`report` must contain non-whitespace text, at most 4,096 Unicode scalar values
and 16 KiB UTF-8 bytes. The harness retains the whole per-instance file without
rotation, retry, deduplication, redaction, upload, issue filing, or replay
re-append. Its existing extension-data limit caps the resulting file at 16 MiB.

One accepted call makes one `AppendFile` RPC and writes one trailing-newline
record. The harness serializes User-scope appends across harness processes that
share this Tau state root and configured instance, then synchronously
`sync_all`s the file. Papercuts are best-effort and non-transactional:
memory-only mode, a full file, an RPC failure, and a final-shutdown timing
race can leave a report unrecorded. Ephemeral sessions use the same
durable per-instance file.

Papercuts are best-effort observations. By design, a traditional call gives
the model an empty result, and awaiting a codemode call returns `None`,
whether or not the append succeeds. Tau still warns in the UI and logs
failures at debug level. Continue the primary task without checking delivery
or retrying.

Reports and clear-created archives are plaintext operational notes retained
indefinitely with per-instance extension state; Tau does not enumerate, expire,
or delete archives automatically.
Do not put secrets, credentials, private keys, access tokens, or unnecessary
personal data in a report. Operators who can inspect Tau state can read
papercuts. Older per-session papercut files remain historical blobs; Tau
does not migrate or merge them automatically.
