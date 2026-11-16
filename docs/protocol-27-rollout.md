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
| `tau-ext-pim` | `2b30cb03c1ce080fd033989afc959fb4ec20fc54` |
| `tau-ext-rostra` | `12b4ca40a96c0acd4fd54268b04022aaac3e2f99` |
| `tau-ext-slack` | `b040f0f66fe987dd77eab0c5e72002983e5925e9` |
| `tau-ext-swarm` | `e84f4cf9ae4d9398b12bf2c6191335a8dbc22c09` |
| `tau-ext-telegram` | `d77be8f5eae812892d7f4c4456821dce70b6bfa9` |
| `tau-ext-xmpp` | `ba4bc70c808258598e4435c96eadb1d504f3838b` |
| `tau-ext-zulip` | `65f6830ef8b4133baf741ba98289119f8e2e404c` |

Slack's package version is 0.9.0; the other six remain 0.1.0.
Telegram also supplies `tau-telegram-gateway`; its authenticated gateway
protocol is separate from the harness protocol.

GCCP, GitHub-watch, GitHub-standalone, and Discord remain independent inputs
outside this core flake. Downstream consumers must track their own approved
revisions. The tau-swarm server is separate from the Swarm extension; preserve
its independent pin.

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
