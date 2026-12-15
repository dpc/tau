<p align="center">
  <img src="docs/logo.svg" width="200" alt="Tau logo">
</p>


# ([dpc's](#other-agents-named-tau)) Tau coding agent

Tau is a minimal Unix-first coding agent for people who want local control, simple process boundaries, and tooling that fits naturally into a command-line environment.

Tau runs its main components as standalone POSIX processes and connects them over stdio and Unix sockets.

**New here?** Follow [Your first Tau task](docs/getting-started.md) from
installation and authentication through a small reviewed repository change,
then stop and resume the saved session. Read its trust/data summary before the
first model request.

Components include:

* UI
* Harness
* LLM provider integration
* Extensions

This architecture has important benefits:

* Starting a component is just running a process — supervise, sandbox, restart, or swap it for anything else that speaks the protocol.
* Components can be system-provided, which pairs well with technologies like NixOS.
* Components can be sandboxed individually using tools like bubblewrap, Docker, jails, or Landlock, according to their actual needs.
* Components can be implemented in any programming language.
* It avoids bringing in web technology where it does not belong.

## Features

See [FEATURES.md](FEATURES.md) for a tour of the major features.


## Sister-projects

[Patchmark](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az3sP3WnHgo1UfwmfmFM9a5cZSSEZR) is a diff-aware language server for Markdown and plain-text review notes. It pairs nicely with Tau's prompt-editing flow: open your prompt in `$EDITOR`, review diffs with language-server help, and leave precise feedback for agents without leaving your normal editing environment.


## Status: heavy development, daily use

Tau is still under heavy development, but it has been a productive daily driver for its developers for weeks. It already has features and design choices that are stronger than those in popular coding agents, while the Unix-centric UX keeps improving quickly.

Recent overview video: [The State of Tau #1](https://www.youtube.com/watch?v=v2Ez2umV9xA).

[![The State of Tau #1](https://i.ytimg.com/vi/v2Ez2umV9xA/hqdefault.jpg)](https://www.youtube.com/watch?v=v2Ez2umV9xA)

Terminal demo:

[![Terminal demo](https://asciinema.org/a/1265333.svg)](https://asciinema.org/a/1265333)

## Installing

The canonical [first-task guide](docs/getting-started.md) explains prerequisites,
provider authentication, a bounded first change, review, troubleshooting, and
resume.

### Native Linux packages

[Tau v0.4.1](https://github.com/dpc/tau/releases/tag/v0.4.1) provides DEB, RPM,
and tar.gz downloads for **amd64 and arm64**. Choose individual component
packages or use `tau-full` for the complete set. The `tau-full` tarball bundles
all ten binaries; the DEB and RPM metapackages require the ten matching
component packages. Verify downloads with the release's
[SHA256SUMS](https://github.com/dpc/tau/releases/download/v0.4.1/SHA256SUMS).
See the [installation guide](docs/getting-started.md#1-install-tau) for exact
downloads and commands. Packages require glibc 2.34 or later; default restricted
extension startup requires Linux 5.12 or later. Package checks do not cover
broad distro, CPU/kernel, or service-lifecycle testing.

### via Nix

Run the tagged release with `nix run github:dpc/tau/v0.4.1`. You can also import
that reference as a flake input. Installing or updating a flake input does not
by itself activate a NixOS configuration or restart Tau.

### via `cargo`

With Rust 1.97 or newer and the native build tools required by dependencies:

```sh
cargo install --locked dpc-tau --version '=0.4.1'
```

The registry installation includes Tau's built-in extensions, not the separately
maintained external integration binaries. See the
[release notes](docs/releases/v0.4.1.md) before upgrading existing state.


## Extensions

Tau runs most capabilities as process extensions. Some standard extensions ship
in this repository; other Tau projects are maintained separately. “External”
below means a separate Tau project, not a third-party project.

### Standard extensions

These extensions ship in the Tau workspace:

| Extension | What it provides |
|---|---|
| [Provider backends](crates/tau-ext-provider-builtin/) | Built-in model providers and provider profile management |
| [Shell and filesystem](crates/tau-ext-shell/) | Shell commands, file operations, locking, and image inspection |
| [Utilities](crates/tau-ext-utils/) | Timers, reminders, and papercut reporting |
| [Web search](crates/tau-ext-websearch/) | Generic web search and URL fetching |
| [Notifications](crates/tau-ext-std-notifications/) | Terminal-facing activity notifications and detached notification commands |

### External Tau projects

Tau maintains these extensions in separate repositories. The Tau flake pins
each project and re-exports the packages listed below.

| Integration | What it provides | Flake package | Source |
|---|---|---|---|
| ACP | Connect a Tau coordinator to operator-launched ACP coding agents (Linux) | `tau-ext-acp` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3AzLDqgMNJNvBEGoQmABDxBSqjQ6h5) |
| Avatar | Desktop character display, speech, and media tools (Linux) | `tau-ext-avatar` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az4Mnx3hDDiEui2NQSqPAMMeuGoYqU) |
| Discord | Bot-account messaging bridge | `tau-ext-discord` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az3xEMWxFEWv7fKYLRhYVCpytsrcSd) |
| GCCP | Agent messaging between harnesses | `tau-ext-gccp` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Azwf4UgifFChk7DEJ1s8m6ZVKcZKK) |
| GitHub Standalone | Inbox bridge for a bot account | `tau-ext-github-standalone` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3AzeY514sMfgDNMC8czs3C1V1MFsaH) |
| GitHub Watch | Personal-account issue and pull-request watches | `tau-ext-github-watch` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az3PEvMYoZ9swP7NuzfrErK9eQUdsR) |
| Notion | Page and data-source tools, read-only by default | `tau-ext-notion` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az4WRqfLq3TPUGZYC67SG3Rh1CQHoL) |
| PIM | Email and calendar tools with approval-gated writes | `tau-ext-pim` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az4FCuiVzFns5iTquhsYCntZyVWCqi) |
| [Rhai](docs/extensions.md#rhai-local-scripting) | Opt-in trusted local scripting | `tau-ext-rhai` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az5RLeoLpNH8Wuba64rZ63u61RkQp) |
| Rostra | Relay-only social client with local state, signed writes, and opt-in notifications | `tau-ext-rostra` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az4LrrRivcgNjJii5wzbjTvA8ttt6o) |
| Slack | Socket Mode text bridge with scoped send/reaction tools and multiple-instance prefixes | `tau-ext-slack` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az3NJhEtKWCbHPa28wDQSYJ8eEfBjg) |
| Swarm | Live session projection and task coordination with a Tau Swarm peer | `tau-ext-swarm` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az38my9x3Rmn6VYtDMiLKgjK3tRv8o) |
| Telegram | Bot API text bridge, plus an optional separately supervised gateway | `tau-ext-telegram`, `tau-telegram-gateway` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az3sPdSePnxtBvP9pTLwUwVgpMU68r) |
| VM | A headless guest with a matching patched `crosvm` (Linux) | `tau-ext-vm`, `tau-ext-vm-crosvm` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az21pH5E9Bbop8mL6DURfd22YNLJ75) |
| XMPP | Disabled-by-default XMPP messaging integration | `tau-ext-xmpp` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3AzpN6uwkd6ok9qRAX5yZaF7w8xzDd) |
| Zulip | Bot message bridge with long polling and scoped send/reaction tools | `tau-ext-zulip` | [Radicle](https://radicle.network/nodes/radicle.dpc.pw/rad%3Az2LFTBWK7VpAwC3Bpxohkh91aqXd) |

To install the Slack extension, for example:

```sh
nix profile install github:dpc/tau#tau-ext-slack
```

Installing an extension makes its executable available on `PATH`. Enable and
configure it in `harness.yaml`, and grant its tools to the roles that need
them. For VM, set `config.crosvm` to the executable in `tau-ext-vm-crosvm`.
See [Configuring extensions](docs/extensions.md) and each project's README
for the full setup.

### Third-party extensions

- [`tau-ext-searxng-search`](https://github.com/akohlsmith/tau-searxng-search),
  maintained by akohlsmith, provides a standalone `searxng_search` tool that queries
  a configured SearXNG instance over HTTP, with configurable engines and
  categories plus optional local-category prioritization. See the project's
  documentation for installation and configuration.

Third-party extensions are independently maintained. Listing one here is not a
compatibility, security, or maintenance endorsement; review its source and
documentation before granting it access to Tau.


## Configuration

Use `tau init` to generate config files.

Use `tau provider add` to create or replace built-in provider profiles, including ChatGPT/Codex, OpenAI-compatible Chat Completions, and OpenRouter profiles; edit `harness.yaml` for harness-owned roles, defaults, and extension settings.

Before using private repositories, review [Trust and data](docs/trust-and-data.md).
For normal stop/resume behavior and conservative upgrades, see
[Session lifecycle and upgrades](docs/lifecycle-and-upgrades.md).

`wait({"timeout_minutes": N})` silently clamps its activating-input deadline to
the global `harness.yaml` bounds. The defaults trade small waits for fewer model
rounds while preserving immediate input delivery:

```yaml
wait_timeout_minimum_minutes: 1
wait_timeout_maximum_minutes: 1440
```

Both bounds are positive, inclusive whole minutes, and the maximum cannot
exceed 65,535 minutes because wait registrations persist their effective value
as `u16`. The minimum cannot exceed the maximum. Argument-free and exact
background-result waits do not use these bounds.

By default, `tau` starts the harness daemon and the CLI UI.

To explore other entry points, run `tau -h`.


## Contributing & Contact

**Preferred:** [Tau Zulip chat](https://tauofunix.zulipchat.com)

* [Discord server](https://discord.gg/zens2jjA3U)
* [`#support:dpc.pw` Matrix channel](https://matrix.to/#/#support:dpc.pw)
* [Rostra p2p social network profile](https://rostra.me/profile/rse1okfyp4yj75i6riwbz86mpmbgna3f7qr66aj1njceqoigjabegy)
* [GitHub Discussions](https://github.com/dpc/tau/discussions) — questions, ideas, general conversation
* [Security policy](SECURITY.md) — private vulnerability reporting; see [`ARCH-tau`](specs/ARCH-tau.md) for system architecture
* [I don't want your PRs anymore](https://dpc.pw/posts/i-dont-want-your-prs-anymore/) — I do not accept pull requests

The [benchmark archive](docs/benchmarks/README.md) records live measurements at specific Tau revisions.

Run `just vale` to lint the README, feature tour, first-task guide, and trust and
data guide. Without Just, run `nix build -L --no-link --no-update-lock-file .#vale`.
The Git hook and CI run the same check.


## License

[Mozilla Public License 2.0](LICENSE)

## Other agents named Tau

Because the author is not very original and forgot to do prior research,
and Tau is just such a good name, there are other coding harnesses called "Tau", like:

* https://github.com/tau-agent/tau - CLI, in Rust, probably quite similar
* https://taulepton.com/
* https://github.com/AbdoKnbGit/tau
* https://alexledger.substack.com/p/tau-the-self-modifying-browser-based

Get used to it, I guess. Now that we can all be so productive,
we'll have forks and personal re-implementations of everything,
with conflicting names.

When you want to be specific, you can call this one "dpc's Tau coding agent".


## AI usage disclosure

[I use LLMs when working on my projects.](https://dpc.pw/posts/he-went-to-the-slop-side/)

Because of its nature, this project is more AI-assisted than most of my other work.
