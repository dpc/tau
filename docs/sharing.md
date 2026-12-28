# Share original blobs and live sockets between machines

Use the same `<tau-blob:…>` key across a small group of trusted Unix hosts.
Keep a participating session running on the host that serves the original.
On an enrolled host, use the key in a participating session or run
`tau blob download tau-blob:0123456789abcdef01234567` to let Tau fetch the
original on a local miss. The download command needs no local session.
You don't need an always-on daemon, shared filesystem or session connection.

**Trust each group member to read any original in the state directory whose key they know.**
That includes pre-existing, protected, trace, recall and ephemeral-session
originals, even if Tau stored them while sharing was off. Group members need
the exact key to read an original. They cannot list, write, delete or pin blobs
on peers. Keep keys confidential: predictable contents can be guessed, and the
96-bit content key does not establish provenance.

## Provision a group

To keep a host out of the group, omit `sharing` or set it to null. Generate a
distinct private Iroh identity seed for each host and one independent group key
for all members. Each secret file must contain exactly 32 random bytes encoded
as 64 lowercase hexadecimal digits, with an optional trailing newline. Use a trusted operator terminal and secret manager. Keep plaintext
out of configuration, shell history, chats and the Nix store.

Install the files at trusted absolute paths. Set the owner to the harness user
and the mode to 0400. For example, use agenix with one encrypted identity per
host and a group secret encrypted for both hosts. Mask the credential files **and their
symlink targets**, including rotated generations, from shell and extension
namespaces; default Tau state masks don't cover `/run/agenix` or
`/run/agenix.d`. Same-user file permissions alone cannot isolate those processes.

With [external extension isolation](extensions.md#who-supplies-filesystem-isolation),
set `extension_outer_prefix` in the participating host's harness configuration
to run every supervised extension through your masking launcher. Have the
launcher mask the sharing credential files, their symlink targets (including
rotated generations), and the harness runtime directory. It can delegate to a
vetted inner sandbox that provides equivalent masks. If it cannot apply the
required protections, it should fail closed. Keep sharing keys separate from
unrelated credentials you grant to specific extensions.

Before enabling sharing, run this on each host to obtain only its public ID:

```sh
tau share public-id --identity-file /run/agenix/tau-share-identity
```

Use your fleet CA and `iroh-ca issue` (iroh-ca-dpc 0.1.0) to issue a certificate
for each public ID. Save the command's stdout on the corresponding host as a
public regular file (lowercase hex with an optional final LF). Use an absolute
path to the file, including for files in the Nix store. Pin the same CA public
key on every host as 64 lowercase hex digits. Keep the CA secret private.

In `harness.yaml` or a harness drop-in on participating hosts only, list the
same 2–16 distinct public IDs, including the local one:

```yaml
sharing:
  ca_root: "<fleet-ca-public-key>"
  certificate_file: /etc/tau/share.cert
  identity_file: /run/agenix/tau-share-identity
  group_key_file: /run/agenix/tau-share-group
  members: ["<first-public-id>", "<second-public-id>"]
```

Sharing applies only to the standard local persistent state directory
(on Linux, `${XDG_STATE_HOME:-$HOME/.local/state}/tau`). Changing HOME or XDG
state home can change that default. Isolate the configuration too for scratch
runs. Alternate harness state directories, memory-only sessions and consumers
of a forwarded blob store don't join. A participating harness checks credentials
at startup; invalid settings or credentials prevent startup.

Use one trusted local state root and runtime directory per host, consistent
blob limits and a common host /tmp namespace for identity coordination.
Protect the worker socket under the harness runtime mask. The first participant
starts a shared endpoint worker, and the worker stops when the last participant
closes. A standalone download joins only after Tau confirms a local miss. It
can fetch originals, but only a participating session enables inbound service.
Don't clone a host identity.

### Upgrade sharing participants

For a compatible Tau update, install the new version and restart participants
when convenient. You don't need to stop them all at once.

Use the same runtime directory and keep the sharing policy unchanged: host
identity, CA, certificate contents, group key, membership, canonical state
root, and both stored and expanded blob limits. Check that both Tau versions can
use the same local worker protocol and interoperate with peers over the sharing
transport.

Installing Tau doesn't replace the running worker. Participants on the new
version can join the existing worker, which normally runs until the last
participant disconnects. If the worker crashes during the rollout, a
participating session on either version can start a replacement if its Tau
executable is still available.

Stop all participants on the affected host before changing credentials,
membership, or other settings that make the worker policy incompatible. Do the
same before running software that can't use the existing worker. If the peer
protocols cannot interoperate, coordinate stopping all participants and
replacing the workers across the affected hosts, even if the local worker
protocol is unchanged.

## What crosses the network

Iroh can contact public n0 address discovery and relay infrastructure and
disclose network addresses to peers. End-to-end encrypted RPC may use a relay.
Each peer presents its public certificate and verifies the other peer's
certificate against the pinned CA and the Iroh-authenticated endpoint ID.
When a certificate expires, Tau closes links, including live sockets.
Renew certificates before they expire and restart all participants.
Certificate names and labels grant no permissions. Tau still checks the
configured endpoint IDs and both peers' proofs of the group key.
Tau queries peers in parallel using randomized per-connection key tags, then
fetches from the first verified positive responder. Peers consult only their local
stores. If a peer is offline or its scan is incomplete, Tau may report the blob
as unavailable rather than absent. Tau limits remote work to 10 seconds, so large
transfers can time out even below the configured byte limits.

In live sessions, Tau consults peers for authorized UI and extension Open and
Stat calls only after confirming the blob is absent locally. **Stat can download
the entire original.** This also applies to reads reaching that harness via
[shell projection](blobs.md#share-blobs-with-a-nested-tau):
nested callers inherit this authority. Listing, retention, replay and internal
store verification remain local.

Both ends enforce their own storage limits. Tau verifies the original, including
its metadata and identity scheme, and publishes an ordinary local copy. That
copy starts its own local retention clock, appears in local UI discovery and is
eligible for sharing again. Later reads don't renew it. Cancellation can race
with publication; copies persist after you disconnect or disable sharing.

## Live socket capabilities

Grant publishing and connecting separately. In the same `sharing` block,
list the exact configured extension instance names on each participating
machine:

```yaml
  socket_publish: [my-publisher]
  socket_connect: [my-forwarder]
```

Both lists default to empty and apply to the local harness. A publisher
creates an unnamed listener with a fresh random `tau-socket:` reference.
Treat the entire reference as a password: anyone who knows it and can use a
connector in the group can request streams while the listener lives. Copying
the reference into a transcript can persist it. Only the publisher decides
what to serve and whether to accept each open.

Attaching checks the local worker first and tries peers on a miss. This lookup
opens no stream and probes no backend. Closing an attachment resets its
streams. Closing the listener revokes all attachments. Losing the worker or
link can reset active streams. If you lose the listener, start again with a
new reference. Existing named services, including provider proxies, stay
private to their harness.

### Use sockets from core-shell

The socket tools run on the shell extension's Unix host. Grant access in only
the directions you need. To let the engineer role expose a test server on the
first host, add `socket_publish: [core-shell]` to the existing
`sharing` block there. Add these top-level settings:

```yaml
extensions:
  core-shell:
    config:
      socket_publish: true
agents:
  role_groups:
    engineer:
      roles:
        engineer:
          enable_tools: [socket_expose, socket_close]
```

On the second host, set `socket_connect: [core-shell]` in `sharing` and add:

```yaml
extensions:
  core-shell:
    config:
      socket_forward: true
agents:
  role_groups:
    engineer:
      roles:
        engineer:
          enable_tools: [socket_forward, socket_close]
```

These settings are independent of shell command allowlists. The tools are off
by default. Check inherited [role settings](agent-roles.md), including the
`sockets` group and `socket:share` tag. Use prefixed tool names for a prefixed
instance. Role settings control model access, not trusted configured peers.

1. Call `socket_expose(target="127.0.0.1:8080")`. Keep `handle` for cleanup.
   Pass the complete secret `socket` value (`tau-socket:` plus 64 lowercase hex
   digits) only to the intended recipient. Tool inputs and results can reach
   model providers and transcripts.
2. On the second host, call `socket_forward(socket=...)`. Each connection to
   the returned `path` requests a fresh duplex stream backed by at most one
   established target connection.
   Setting up the forward doesn't probe the server. A successful local
   connection doesn't guarantee a successful backend dial.
3. Each caller can use `socket_close(handle=...)` with its own handle.
   Closing the forward removes its path. Closing the exposure revokes all
   forwards. Finish the application exchange before closing: withdrawal
   interrupts active streams, and closing a local socket alone doesn't
   confirm remote delivery. Unloading the agent, ending a tracked side agent
   or stopping the shell retires its handles. Replay never restores them.

**Exposure delegates the service's authority.** The publisher can choose any
reachable absolute Unix stream socket path or TCP destination. TCP targets
require a nonzero port and accept hostnames and non-loopback IP addresses.
Bracket IPv6 addresses and use a numeric scope ID if needed, as in
`[fe80::1%3]:443`. Replace the old `socket_targets` setting with
`socket_publish: true`; the old key is rejected.

The core-shell extension process resolves names and dials on each open. To
limit reachability, sandbox the extension process itself. Sandboxing only the
commands it spawns leaves the socket tools with the extension's access.
The destination sees the exposing shell, not the caller. DNS answers, bound
addresses, and symlinks can change between connections. Avoid exposing
privileged endpoints, including provider and operator sockets.

Anyone who can reach the forward's private path can use it, including other
processes running as the same user. Each shell instance allows up to eight
controls and eight concurrent stream jobs. DNS and all dial attempts share a
four-second budget per open. The adapter tries another address in the same offer
only after a definitive connect failure. A stalled system name lookup cannot be
interrupted and occupies a stream slot until it returns.
