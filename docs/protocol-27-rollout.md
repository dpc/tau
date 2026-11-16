# Protocol 27 source integration and deployment handoff

Protocol **27.0** gives the harness ownership of provider retries through the
Prepare/Prepared/Ready exchange and single-use Execute/Release grants.
The [SDK 0.42.0 publication record](sdk-releases.md#published-sdk-0420-harness-owned-provider-retries)
records registry acceptance. Rebuild configured extensions together: the
major-version gate rejects 26.x before Configure.

This source integration does not authorize an application release, downstream
activation, or service restarts.

## Compatible package closure

Tau re-exports independently built extension packages instead of rebuilding
their sources against the workspace SDK. The seven locked inputs identify this
published source cohort:

| Input | Revision |
| --- | --- |
| `tau-ext-pim` | `55dd3a4dfe091c529eee1374e328607f286f5407` |
| `tau-ext-rostra` | `a1cba02af83fef87c2b2c73110cdf11ae0dd7829` |
| `tau-ext-slack` | `b040f0f66fe987dd77eab0c5e72002983e5925e9` |
| `tau-ext-swarm` | `2a12dcbde10f40bde0e18aa5a015fe29435d746f` |
| `tau-ext-telegram` | `f8c89d12b9b4361f5e3d888ef2f22e7803a8aa99` |
| `tau-ext-xmpp` | `fe40cfccb9e0263aff1b5035d3aa24595e31b056` |
| `tau-ext-zulip` | `07d328435d74924753707d536887dcd3bfffaa4d` |

Slack's package version is 0.9.0; the other six remain 0.1.0.
Telegram also supplies `tau-telegram-gateway`; its authenticated gateway
protocol is separate from the harness protocol.

GCCP, GitHub-watch, GitHub-standalone, and Discord remain independent inputs
outside this core flake. Downstream consumers must track their own approved
revisions. The tau-swarm server is separate from the Swarm extension; preserve
its independent pin.

The guide-ownership cutover also accepts these independently published inputs:

| Independent downstream input | Revision |
| --- | --- |
| `tau-ext-github-standalone` | `0cddd52048709a51d68b66ef07248ea153dcd334` |
| `tau-ext-discord` | `469e690b90d5d6ab600500c991fed5d5f1e3ff8f` |

These two packages and the seven nested inputs own their installed guides. Keep
their immutable share assets with the executables for as long as existing
agents retain frozen skill paths. Preserve advertisement metadata: Telegram,
Slack, and Zulip advertise their descriptions; the other six guides remain
searchable without advertisement. This changes guide ownership, not the
protocol, tools granted, enabled extensions, or running services. See
[extension-owned guides](extensions.md#extension-owned-guides) for installation
and lifetime limits.

## Handoff

1. Validate the candidate with full SelfCI and check the package closure from
   its locked flake. Source publication requires separate approval.
2. Refresh the downstream Tau input **and all seven nested extension nodes**.
   Overrides can retain old peers even after updating the core pin. Check the
   resolved revisions, package versions, and protocol compatibility.
3. Coordinate harnesses, UI clients, and configured extensions before separately
    authorized activation. Installed packages do not identify the processes
    running. Do not infer restart permission from source publication.

The [protocol-15 checklist](protocol-15-rollout.md) records an earlier rollout,
not the current package closure.
