# Share original blobs and live sockets between machines

Use the same `<tau-blob:…>` key across a small trusted group of Unix hosts.
Start a participating session on each machine, then use the key on the receiving
machine. You don't need an always-on daemon, a shared filesystem or a session
connection. Standalone `tau blob download` reads only local originals.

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

Before enabling sharing, run this on each host to obtain only its public ID:

```sh
tau share public-id --identity-file /run/agenix/tau-share-identity
```

In `harness.yaml` or a harness drop-in on participating hosts only, list the
same 2–16 distinct public IDs, including the local one:

```yaml
sharing:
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
Protect the worker socket under the harness runtime mask. The first participating
session starts a shared endpoint worker. The worker stops when the last
participant closes.
Stop all participants before changing credentials, membership or software.
Don't clone a host identity.

## What crosses the network

Iroh can contact public n0 address discovery and relay infrastructure and
disclose network addresses to peers. End-to-end encrypted RPC may use a relay.
Tau checks configured endpoint IDs and mutual proofs of the group key.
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
