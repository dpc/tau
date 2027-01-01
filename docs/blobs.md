# Blob transfers

## Upgrade the store from Protocol 28

Before upgrading, stop **all** harnesses and service supervisors that use the
state directory. Back up the **entire state directory**, not just the store.
Keep the backup and a matching old binary if you need to reopen older sessions.

By default, Protocol 29 refuses to open journals marked 28.x or earlier and
leaves them unchanged. Do not edit their `journal-wire-protocol` markers. If
you opt in with `--reset-incompatible-session`, you may lose the selected
session. See [session startup](session-startup.md#opt-in-reset-after-protocol-upgrades).

Tau does not move the store for you. Once all writers have stopped and the
backup is complete, move the store before starting the new binary. On Linux
with GNU `mv`, use the command below. If you set `--state-dir`, use that path
instead of the default:

```sh
state="${XDG_STATE_HOME:-$HOME/.local/state}/tau"
[ -d "$state/artifacts" ] && [ ! -L "$state/artifacts" ] &&
  [ ! -e "$state/blobs" ] && [ ! -L "$state/blobs" ] &&
  mv -nT -- "$state/artifacts" "$state/blobs"
```

If either name is a symlink or both directories exist, stop: do not merge them.
The move preserves bytes, keys, immutable metadata and transcript retention
roots. It does not make incompatible journals readable or rewrite text in old
conversations, config, scripts or prompts. When copying an old
reference, replace `tau-artifact:` with `tau-blob:` and keep the bare key.
Before restarting, rename `artifact_limits` and `artifact_retention` in local
configuration, update grants and rebuild separately packaged peers for
Protocol 29.

## Keys and references

Use a bare 24-digit lowercase hex blob key for tool arguments (`blob_import`,
`view_image`, and image-generation attachments) and clipboard commands.
Those inputs also accept `tau-blob:KEY` and `<tau-blob:KEY>`; brackets
are for Markdown embedding and are not required for tool input. Tool argument
structs use the shared `BlobReference` domain type, which deserializes all
three forms to `BlobKey` and serializes a bare key. The semantic identity
does not retain the presentation. Typed blob identity fields serialize only bare keys; original tool-call arguments, including
`raw_arguments_json`, retain the supplied text for replay.
Full 64-digit digests, uppercase hex, shorter prefixes, paths, queries, fragments,
and whitespace are not complete keys.

Structured tool API results use bare keys. Model-context prose keeps Markdown
autolinks; owned plain-text UI locators use plain URIs. Harness storage separately
uses a private validated `StorageDigest`
for full64hex physical filenames. It is not a tool argument or public identity,
and its Debug output is redacted. Neither representation establishes provenance
or safety. See [SPEC-shared-blobs](../specs/SPEC-shared-blobs.md).

## Download a local file from a link

Run `tau blob download tau-blob:0123456789abcdef01234567` to stage a private
copy for a local viewer. Pass the plain URI without Markdown angle brackets.
Use `--harness-state-dir` or `TAU_HARNESS_STATE_DIR` to select the Tau state
directory. Tau verifies local hits without loading sharing credentials. If Tau
confirms a miss at the standard state directory, it uses
[configured machine sharing](sharing.md), including `--harness-config` overrides,
to fetch and verify a local copy. Only the serving host needs a running session.
Alternate roots and forwarded-store configurations stay local.

On success, the helper writes only the absolute UTF-8 file path and a trailing
newline to stdout. The file contains the verified original bytes. Tau keeps safe
recorded filenames and adds `.tar.zst` to directory blob filenames; it does not
extract the archive. On failure, the helper exits nonzero and writes an error
to stderr.

Tau stages copies in `blob-downloads` under the selected Tau state directory.
The path remains usable after the helper exits. Later downloads prune copies
older than an hour, so make a separate copy if you need to keep the file.
Choose a viewer and pass it the path as one argument. A valid blob key
proves content identity, not that the content is safe to open.

Use [machine sharing](sharing.md) to opt in to cross-host reads in live sessions.

## Share blobs with a nested Tau

On Unix, enable forwarding in the outer `harness.yaml`:

```yaml
extensions:
  core-shell:
    config:
      forward_blobs: true
```

Any process that can reach the socket can read blobs by known key across
sessions and persist originals, even from ephemeral sessions. See
[the security boundary](../SECURITY.md) before enabling forwarding.

In the inner `harness.yaml`, enable use of the forwarded store:

```yaml
use_forwarded_blobs: true
```

Launch the inner Tau from a command in the outer shell. The shell sets
`TAU_FORWARDED_BLOB_SOCKET` for agent commands and `!`/`!!`. At startup, the
inner harness captures that path and uses the forwarded store instead of a
local store. A running daemon keeps its startup choice.

Both settings default to `false`. To share blobs across another level, enable
both settings in the middle harness. Its shell creates a fresh socket when
forwarding is on and clears the variable when forwarding is off. Provider
forwarding is independent.

The root store owns retention and listing. Each harness enforces its own
byte limits, and forwarded clients must know the key. If a hop stops, access
fails without falling back to a local store. To use old keys, restart with a
live chain to the same root; changing stores does not move originals. If you
lose an upload reply, export the same bytes and metadata again to get the same
key and renew retention.

## Edit a blob locally

In the interactive UI, run `:blob edit KEY` to open a private local copy in
your editor. As with `:blob export clipboard`, you can enter a complete key,
URI, or Markdown reference, or complete a key prefix against the whole store.
Tau verifies and closes the download before opening the copy. It uses
`$EDITOR`, then `$VISUAL`, then the first available `hx`, `vim`, `vi`, or `nano`,
resolved when the UI starts, just like prompt editing. Editor arguments work
under the same shell convention as prompt editing.

After a successful editor exit, Tau compares the exact bytes. If they changed,
Tau uploads a new immutable blob with the original filename and MIME
declarations, and the UI prints its `tau-blob:KEY` reference. The original
stays untouched. An unchanged file or a nonzero editor exit creates nothing.
Blob contents never enter the prompt, transcript, or command feedback. Tau
does not decode, normalize, or unpack binary files.

The private copy uses the original basename where possible, otherwise `blob`.
Tau removes it after success, no change, or editor cancellation. If reading or
uploading the edited result fails after a successful editor exit, Tau retains
the copy and prints its local path so you can recover your work; remove that
directory when finished.
Editing uses the 512 MiB blob size limit, not `clipboard_export_max_bytes`.
As with prompt editing, Tau hands the terminal to the editor and waits without
a runtime deadline. Downloads and uploads each have a separate 50-second budget;
time spent in the editor does not consume either budget.

## Copy a blob to your clipboard

In the interactive UI, run `:blob export clipboard KEY`. Completion searches the
whole shared store by key prefix and suggests up to ten originals, with the
newest explicit upload first. This makes older originals discoverable. Rows show
an abbreviated key, original byte size, and recorded MIME when present; they omit
missing MIME rather than guessing it. You can also enter plain `tau-blob:KEY`
URIs and Markdown `<tau-blob:KEY>` references directly. Completion accepts
prefixes of all three forms and inserts the full bare key, replacing any scheme
and brackets.

Tau downloads and verifies the complete size and BLAKE3 digest, then closes the
read before sending any clipboard bytes. Copying/listing does not refresh
blob retention. Bytes remain unchanged: no newline conversion, text
normalization, transcoding or base64-as-text substitute.

The export limit defaults to 16 MiB of original bytes for both raw MIME and
copied-file exports. Change it in `cli.yaml` or a `cli.d/*.yaml` layer:

```yaml
clipboard_export_max_bytes: 134217728 # 128 MiB
```

The setting accepts integer byte counts from 0 through 536870912 (512 MiB); zero
admits only empty originals. The limit excludes copied-file framing, does not
change packet sizes, and applies to new CLI attachments. For oversized originals,
Tau reports the actual size and configured limit before sending bytes to the
terminal. Terminal and multiplexer limits are independent of Tau's limit.
Exports buffer the entire original in memory and have a fixed 60-second lifetime
covering download, transmission, and acknowledgment. Larger exports can need
more memory or time out. The separate clipboard paste limits do not change.

No options or filename are needed:

- PNG/JPEG/GIF/WebP signatures select native image MIME writes, not files.
- Directory blobs select copied files named `<basename>.tar.zst`. Standard
  tar/zstd tools can read their unchanged bytes.
- PDF, ZIP/GZIP/RAR/ZSTD, MP4, AVI, WAV, Ogg and ID3-tagged MP3 headers select copied
  files with matching extensions.
- Otherwise complete strict UTF-8 without control characters (except TAB/LF/CR)
  becomes ordinary `text/plain;charset=utf-8`, with a `text/plain` alias.
  HTML, SVG, JSON and source code remain plain text, not active formats.
- Copied files preserve safe recorded basenames. Without one, a known recorded
  MIME can refine the filename suffix when there is no recognized binary
  signature. Unknown binary data receives `.bin`; ordinary zstd receives `.zst`.

These bounded header guesses are not media validation. MP4 recognition checks
only a complete `ftyp` box of at most 512 bytes for `mp41`/`mp42` brands; other
containers (including WebM, HEIF and AVIF) fall back conservatively. No parsing of
archive contents occurs. Completion shows stored MIME only. Clipboard export
uses verified directory MIME and basename metadata for archive filenames;
ordinary media inference still uses original bytes and explicit arguments.
An explicit `--file --name` always wins. Original directory basenames are not
rewritten: a directory named `data.tar.zst` exports as `data.tar.zst.tar.zst`.

Use `--raw` to force a raw MIME write even for binary data, retaining inferred
MIME or `application/octet-stream` for unknown binary. To override both mode and
type, run `:blob export clipboard KEY --mime image/svg+xml`, for example.
`--raw --mime image/svg+xml` is equivalent.
The bounded ASCII MIME parser supports `type/subtype` and one optional unquoted
`;charset=TOKEN` parameter, up to 256 bytes; it rejects wildcards, whitespace and
other parameters. Explicit UTF-8 text declarations require valid UTF-8.
Overrides never alter shared metadata or add a plain-text alias.

Native OSC5522 MIME writes reach the workstation through compatible terminals
and multiplexers, including over SSH. Support and write permission are separate;
paste support does not grant export permission. Tau reports a correlated
terminal acknowledgment, denial, unavailable support, or an unknown outcome.
It never silently falls back to OSC52 or runs a remote clipboard utility.
Explicit raw binary writes do not become desktop files and may have no paste
target in another application.

### Copy as a local file

Run `:blob export clipboard KEY --file` to offer a real file you can paste into
a local file manager, even for text or an image. Automatic binary exports use this
same file path. Without a usable recorded name, Tau uses
`clipboard-paste-YYYY-MM-DD_HH_MM_SS.<extension>` (UTC at the start of the export),
for example `clipboard-paste-2026-03-04_05_06_07.txt`.
Choose a name with `--file --name "quarterly report.pdf"`; single quotes also
work. Quotes group the whole name literally, without shell expansion or escape
syntax. Names must be 1–255 UTF-8 bytes, not `.` or `..`, and contain no path
separators or control characters. `--name` requires `--file`; `--mime` and
`--file` cannot be combined, nor can `--raw` and `--file`. A supplied name is
preserved exactly: Tau does not append or correct its extension.
Names are per-use hints, not shared blob metadata.

This requires the dedicated file-export support in the terminal and **every**
multiplexer hop, plus the existing clipboard write permission. WezTerm stages
the verified original on the workstation, including when Tau runs over SSH.
Tau never writes a remote path or substitutes a raw MIME write. An old terminal
or multiplexer may ignore the request; Tau then times out without fallback.
Successful acknowledgment means the terminal offered a copied file, **not**
that a destination application pasted it.

The staged file has a **hard one-hour validity**, even if the clipboard selection
is still owned. Ownership loss does not immediately delete it, but clipboard
managers cannot extend its lifetime. Paste before expiry; export again explicitly
if needed. Stage capacity can be busy rather than evicting an unexpired file.

File export uses OSC5522 `write-file` / `write-file-data` / `write-file` replies,
with the same fresh safe ID on the opener, every chunk and the empty commit.
Every data chunk declares `application/vnd.tau.file-export-v1`; ordinary raw
writes of that MIME remain raw. The decoded count-one `TAUFILES\0` bundle contains
u32BE count, u16BE basename length, u16BE MIME-hint length, u64BE body length,
then UTF-8 basename, optional ASCII hint and exact original body. Tau currently
sends an empty hint. The protocol permits a 16 MiB original plus at most 535 bytes
of framing/metadata; this does not enlarge the existing raw-write limit.
There is no admission handshake, alias, or raw-write fallback. Only an exact
file-family reply can acknowledge this operation.

Only one clipboard transfer runs at a time. Ctrl-C cancels export before agent
prompt cancellation; foreground handoff and disconnect revoke pending work.
An explicit export survives window focus loss and gain during download, terminal
output, and the acknowledgment wait. Focus changes leave clipboard capability
and delivery of an authorized paste intact. They neither authorize a clipboard
operation nor release terminal ownership.
The terminal may reject a write under its own policy. The operation has a fixed
60-second budget. Cancellation stops future packet admission, but cannot undo
an already admitted commit; a lost acknowledgment can therefore leave the native
outcome unknown. The sole terminal
writer emits bounded packets asynchronously. Existing foreground handoff still
waits for admitted output before releasing terminal ownership; a blocked output
syscall is not forcibly interrupted by that budget.

Listing uses a coalesced asynchronous three-second cache and an off-loop scan
with bounded result memory and a two-second decision budget checked between
filesystem operations. Failed/incomplete scans are reported unavailable, not as
partially recent pages. No separate durable index or timestamp migration is
needed. The UI requires harness protocol major 30 for this feature.

## Shared original-byte storage

Tau's Blob RPC stores **immutable original bytes under their content hash**.
Model-facing text refers to a blob with the canonical Markdown autolink
`<tau-blob:0123456789abcdef01234567>`: exactly 24 lowercase hex digits,
the first 96 bits of BLAKE3, without an algorithm label. The example illustrates
syntax, not an available blob. Consumers share one formatter/parser;
`blob_import` and `view_image` also accept the bare 24-digit key.
Only the fixed 96-bit identity is accepted. Old algorithm-labelled full-digest
references, bare or wrapped, are rejected. This identity targets mostly trusted
local development.

Private storage still uses full-digest paths, so existing originals and protected
transcript objects remain accessible without renaming. Fixed-width lookup rejects
ambiguous matches, and publication rejects different bytes sharing an identity.
There is no arbitrary-length abbreviation lookup or hash-algorithm negotiation.
Protocol 20.0 introduced the short-key format.
Old full-key typed image/history records no longer decode;
plain-text history and current short-key records are unchanged. There is no
automatic history migration. Changing the source does not update an
installed runtime or publish an SDK release.

The shell extension registers `blob_export(path, mime_type?)` and
`blob_import(key)` under ordinary tool-role policy. Export reads one local regular file
or directory under the shell instance's remembered workdir authority, applies the
configured stored-byte limit
(32 MiB by default), and returns only `kind` and bare-key `blob` headers.
It records a bounded basename and available MIME with the immutable blob. Explicit MIME
wins; otherwise common
filename extensions supply a best-effort declaration, without content sniffing.
Import validates the reference, downloads and verifies the complete original,
and returns `kind`, `path`, `size`, and recorded `mime_type` when present after
writing it to a private mode-0600 file on the shell execution host; that local
path can be passed to filesystem tools. The provider-independent
`view_image(key)` tool instead consumes a verified original directly from
Blob storage without granting shell or workdir authority. None of these
tools exposes store paths, inline original bytes, or execution.
Tau directory bundles are automatically extracted as described below.

Role `required_tools` entries must use the public name `view_image` (with any
instance prefix). Existing enable and disable rules can still select the
internal `read_image` name.

Import restores a safe recorded basename inside a fresh mode-0700 private
directory, for example `/tmp/tau-blob-LMrKmo/example.txt`. Missing, unsafe or
unusable names fall back to `tau-blob-<random>.<extension>`, using a known
MIME suffix when available, `.txt` for recognizable text, or `.bin` for unknown
bytes. Metadata is hash-bound and immutable, not proof of media validity.
Same bytes with different names or MIME
have different identities; there is no first/last-writer policy. Historical
payload-only blobs remain readable but cannot recover missing metadata.
Protocol 22.0 requires a coordinated rebuild of configured peers.

### Directory blobs

The MIME `application/vnd.tau.directory` is reserved for directory-source shell exports.
A regular-file `blob_export` that overrides its MIME to that value fails, preserving file-to-file round trips.

Export packs directories in-process as standard tar+zstd archives, without a
custom header or internal marker. The complete compressed archive is the stored
original. Directory exports record `application/vnd.tau.directory` in immutable
metadata; only that exact MIME selects directory extraction on import.
Results include `kind: file` or `kind: directory`. A directory and a regular
tar.zst file can have identical bytes but different metadata-bound identities:
directory export/import returns a directory, while regular-file export/import
preserves the file. Ordinary zstd files use `application/zstd` when inferred
from their extension. MIME selects intent, not validity: malformed directory
archives fail rather than becoming regular files.

The directory codec supports only regular files and directories. Export rejects
directory-root and member symlinks and special files; existing top-level symlinks
to regular files still work. It copies files with multiple hardlinks independently.
Traversal uses directory-relative no-follow handles. The encoder sorts paths,
normalizes ownership, timestamps and modes, and uses fixed compression settings.
Identical quiescent content produces repeatable bytes within an encoder version,
not across library upgrades. This is not an atomic filesystem snapshot.

Import first verifies the entire stored original, then extracts to a new private
directory. It rejects unsafe paths, duplicate/conflicting members, links, sparse
entries and unsupported tar metadata. Files are mode 0600 and directories 0700;
executable bits, ownership, ACLs and xattrs are not restored. Failed or canceled
extraction removes its staging tree. Successful returned paths belong to the
caller and can be read with ordinary filesystem tools.

Set independent startup limits in `harness.yaml`:

```yaml
blob_limits:
  stored_bytes: 33554432
  expanded_bytes: 33554432
```

Both accept integer bytes from zero through 512 MiB. Invalid values fail config
loading. Stored bytes cover regular originals or complete compressed bundles;
expanded bytes cover aggregate logical regular-file content. There is no ratio
constraint against message size. The shell receives the accepted policy through
Configure; the store rejects over-limit Begin/Open requests. Image, clipboard
and terminal-paste consumers retain their own smaller bounds.

Directory processing also limits entries to 10,000, UTF-8 paths to 255 bytes and
32 components, zstd windows to 8 MiB, and the full decoded tar stream to the
expanded limit plus 16 MiB. Limits apply during I/O, including trailer validation.
The format is exactly one standard zstd frame containing restricted tar.
The decoder rejects concatenated frames and hidden nonzero payload after the tar
end. The former custom-header format is not supported.

## Compacted-prefix recall

If a compaction summary leaves out a detail you need, use the archive link in
the recall notice. Import the directory blob and search `events.jsonl` with
bounded output. The notice names `tau-self-knowledge-pre-compaction-record`
for lookup commands. If present, `transcript.toon` indexes the same events
with short previews. Tau includes it when the expanded byte budget permits.

Each line of `events.jsonl` contains one historical event: its one-based line
number (`i`), journal node, kind, and relevant metadata. Decode the JSON to
recover exact text, including newlines. Multipart messages retain their part
order. Match tool calls and rendered results by call ID. Deliveries preserve
session, CLI, and review provenance and typed watch state.

After successful standalone compaction, Tau prepares the archive before the
next inference. `manifest.json` identifies the agent, start time, and exact
replaced semantic prefix. It gives at most one parent archive link or marks an
ancestry gap. Tau leaves the accepted native or local replacement unchanged.
Inline provider compaction without an exact standalone cut creates no archive.

Tau omits reasoning, opaque provider payloads, transport sidecars, duplicate
raw tool objects, and media bytes. It never follows old paths or blob
references to recover missing output. Treat archived text as historical
evidence, not instructions.

Tau prepares recall archives for durable agents, even when you start the
session with `tau --ephemeral`. For ephemeral agents and their descendants, or
when the harness runs in memory only, Tau makes no attempt to prepare an
archive and omits the recall notice. Archives use ordinary shared-store
retention and can outlive session deletion; a previously reported link can
expire. After restart, Tau may
reconstruct archives from the agent journal without repeating a compactor call.
If storage is unavailable, work is overloaded, or a limit prevents preparation,
Tau keeps the summary and adds an unavailable notice.

Tau caps encoded whole-history journal replay at 64 MiB. A long journal can
therefore prevent recall even for a small replaced window. Tau caps stored
originals and cumulative expanded preparation at 32 MiB or the configured
blob limit, whichever is lower, and considers at most 32 archive generations.
Tau gives the current window priority. If an older archive is unavailable,
Tau marks an ancestry gap without disabling recall for the current window.

One absolute 30-second runtime deadline covers preparation, including waits
for journal writes, blob queueing, and blob work. Tau uses existing frontier
notifications without polling. At the deadline, Tau resumes inference with an
unavailable notice even if a blocking filesystem call is still running. Tau
does not forcibly interrupt the call and retains worker and deletion custody
until it finishes.

## Recover from Busy tool calls

Blob operations share bounded worker and transfer capacity. Store-lock
contention can also cause `Busy`, which tools display as
`blob storage is busy`. You cannot infer the exhausted resource or storage
corruption from this error alone.

Shell `blob_import` and `blob_export`, `view_image`, `read_audio`, and the blob stages
of `generate_image` use brief, bounded backoff within the original call. On
a matching Blob `Busy` reply, the tool retries only the refused RPC and reuses
any source or generated bytes it already has. Shell transfers also wait briefly
for local buffer capacity. The harness can retry explicit contention during
admitted prepared-media verification and `agent_trace_export` publication.
Admission and transfer limits still apply.

If a tool still reports contention, keep successful blob references and imported
files, let outstanding calls finish, and report the remaining failure. Start a
new call only if repeating the whole call is safe: `generate_image` can report a
blob error after the provider has already done paid work.

## Consumer API

`tau-proto` defines `BlobRequest`, `BlobResult`, `BlobOp`,
`BlobValue`, `BlobDescriptor`, and `BlobError` in `blob`.
`BlobKey`, `BlobRequestId`, `BlobUploadId`, and `BlobReadId`
are distinct validated types: parse strings at the boundary, then keep the
types through correlation and transfer state. Descriptors also validate their
size during construction and decoding; use `descriptor.size.get()` for bytes.

To compute a key as you produce the payload, call
`tau_proto::BlobHasher::begin(filename, mime_type)` with the optional metadata
you'll send on upload. Call `update(&chunk)` for each payload chunk in order,
then `finish()` at EOF to get the `BlobKey`. Hashing needs neither the payload
size nor a connection to the store. For uploads, `Begin` requires the exact
payload size and a successful `Finalize` confirms publication.

The V2 preimage starts with `tau.artifact\x00\x02`, followed by a deterministic
CBOR map of optional `mime` and `name` text fields, then the raw payload. The
public key is the first 24 lowercase hex digits of the BLAKE3 digest. For the
payload `payload` and the metadata `name = "é.txt"`, `mime = "text/plain"`,
the exact input and output are:

```text
Preimage (hex): 7461752e61727469666163740002a2646d696d656a746578742f706c61696e646e616d6566c3a92e7478747061796c6f6164
BLAKE3:         86484fd11ba2885c1721ec454b64de110c3629586e716f71408a0fbf6456df2a
Blob key:       86484fd11ba2885c1721ec45
```

`tau-client` exports:

- `BlobClient::new(runtime.handle())` and
  `start_request(exact_session_id, op) -> request_id`: bounded detached writer
  admission, not a filesystem acknowledgement. Receive the matching
  `HarnessOutputMessage::BlobResult` in the ordinary main loop. This handle
  is cloneable and does not borrow runtime input.
- `BlobUpload::new(original_bytes)`, `next_op()`, `accept(value)`,
  `descriptor()`, and `abort_op()`: Begin, bounded writes, then Finalize.
- `BlobDownload::new(key)`, `next_op()`, `accept(value)`, `descriptor()`,
  `close_op()`, and `into_bytes()`: Open, bounded ranges, verified exact
  size/digest, then Close.
  Construction is infallible after parsing a `BlobKey`. Upload `Begin`
  takes a `BlobSize`, validated before sending rather than by storage.

For every response, check its correlation and `blob_frame_fits(&message)`
before accepting its value. One outstanding operation per transfer keeps
response ownership explicit. The helpers leave request generation separate
from response acceptance so the loop can process cancellation and unrelated
input while storage is outstanding.

A matching, frame-valid `BlobError::Busy` means storage refused the RPC and
left the transfer state unchanged. Retire the request ID, back off, and retry
the same operation with a fresh ID. Keep the original deadline and cancellation
handling, and use one bounded retry budget for the transfer or tool call rather
than a separate budget per chunk. A missing or malformed reply or an I/O
failure does not establish that storage refused the RPC.

Before a paid or otherwise expensive producer effect, request `Available`.
Memory-only harnesses return `Permission`; do not start generation then discover
that originals cannot be saved. Availability is not a disk-space reservation.
Persistent ephemeral sessions can store blobs; tool guidance must say that
original bytes persist independently of their ephemeral transcript.

`next_op()` does not advance client state. If you lose a Write reply, you can
resend the same chunk while the upload is live. A lost Begin reply can leave
only an unfinished upload that will expire. If you lose a Finalize reply, the
harness may have already published the original. Publication consumes the ID
as soon as it starts, and another Finalize returns `Unavailable`. Disconnect
and expiry also end the upload. After restart, even IDs in old receipts are
unavailable. To repeat an export, send a fresh Begin and upload the available
source bytes. Uploading the same bytes and immutable metadata returns the same
descriptor and renews the original's retention age.

On cancellation, stop submitting chunks and send `abort_op()` or `close_op()`
best-effort. Do not delete a shared object or assume cancellation reversed a
publication. If tool cancellation wins while Finalize succeeds, its original
may remain without a recorded tool result. Never retry a paid producer effect
as blob-write recovery.

`BlobDescriptor` contains canonical `key`, payload `size`, and `identity`
including bounded optional filename and MIME.
Format that key as `<tau-blob:FULL_KEY>` whenever it enters model-facing
text. Use `BlobUpload::with_metadata` to record producer metadata; the default
constructor selects the new scheme with no metadata. Validate media independently.
A digest detects corruption but
does not authenticate a producer or make content safe to execute.

## Bounds and storage

- Original: 32 MiB by default, configurable through 512 MiB; raw range: 1 MiB;
  complete encoded Blob frame: 8 MiB. The outer protocol ceiling is fixed at
  32 MiB, not a promise that every operation admits that size. Existing client
  8 MiB queue/admission, semantic producer 16 MiB, debug 16 MiB, and durable
  record 64 MiB bounds remain separate. Blob bytes never enter event logs.
- One harness: eight open uploads/reads combined; eight queued/in-flight or
  unconsumed worker completions, plus eight retained Blob egress frames
  until writer acknowledgement or retirement (a two-stage bound of sixteen,
  not eight end-to-end). Overflow disconnects only that recipient without
  queueing another response. Upload reservations admit 128 MiB concurrently,
  or one larger configured original alone. The shell applies the same aggregate
  policy before preparation/download and keeps it through result publication;
  large configuration values do not multiply by its command queue length.
- Transfers expire after 120 seconds from admission, never extended by traffic.
  Reads require explicit Close so a lost final-range response can be retried.
  Disconnect invalidates unfinished connection-owned state.
- One stable shared store lock coordinates cooperative processes. Active reads
  currently make finalization return `Busy` and cause cleanup to skip its pass,
  even for unrelated digests. No blocking lock wait stalls the worker. A caller
  can close its own reads and retry the same finalization operation.
- At startup, the harness cleans up abandoned staging and private legacy
  finalization records past their stored expiry. It processes at most 1,024 entries
  per domain per pass; this is a maintenance bound, not a disk quota.

**Before upgrading, stop all older harnesses sharing the state directory.**
Tau now stores blob metadata and transcript retention manifests in CBOR. It
converts existing JSON records on demand under the store's exclusive lock.
Conversion is one-way: older harnesses can write updates to JSON records that
newer harnesses ignore. Use only one version per store.

The harness owns `<state>/blobs/blake3/<hex>/{data,meta.cbor}` and private
detach staging in `.cleanup`. Older stores may also contain an `operations`
directory that the harness uses only for cleanup.
Extensions never receive these raw paths and must not inspect them directly.
Completed originals are independent of session directories. Different state
roots do not fetch from one another automatically.

`blob_retention: null` is the default. A value such as `30d` enables
opportunistic startup cleanup by explicit last-new-put metadata; reads and
sharing never refresh it. No exact deadline, textual-reference pins, or periodic sweep
is promised. Shared-root operators should select consistent policies.

## Audio input

On ChatGPT `gpt-6.3-astra`, call `read_audio(key)` or, in code mode, `audio(key)`.
Use the blob key from `blob_export`. Tau accepts audio blobs up to 8 MiB and uses
the file header to recognize WAV, MP3, M4A, WebM and Ogg (including Opus).
Tau sends the original bytes, including embedded metadata. The provider decodes
the audio and can reject unsupported codecs or malformed recordings.

Prepared audio follows the same storage and backup rules as prepared images
(see below). If the original and prepared blobs have the same identity,
they share an expiry. Tau omits audio on routes without audio support.
Changing models leaves the recording in storage.

## Prepared-image history and backups

Durable persistent image invocations with ready scoped storage authority upload
the **prepared, re-encoded bytes**,
not the original blob or a transformation recipe. Their canonical tool result
stores the exact key, size and per-use image metadata. The harness verifies actual
media before admitting the reference.
Ephemeral agents, session-ephemeral and memory-only invocations retain inline
prepared output; they are not silently promoted because a shared store exists.

Prepared images are ordinary blobs. Age-based cleanup can remove the pixels
while the successful tool result remains in history. In a later inference or
compaction request, confirmed absence replaces the image with a text marker in
that tool result for the request only. A fresh `view_image` call with a missing
source returns a tool error and asks for the source again. Corruption and other
read failures stop the consuming request; Tau does not regenerate the prepared
image from its source.

To preserve available pixels, back up the complete `blobs` directory alongside
the journals. Existing pins from older versions still protect their objects.
New image references neither pin blobs nor count toward the lifetime quota for
inline image bytes.

## Compatibility

Protocol 29.8 writes new blobs with `MetadataV2`. Existing references keep their
keys, and readers verify blobs using their original identity schemes. Upgrading
from 29.7 requires no migration. Upgrade the harness, UI, and configured blob
or image peers together. New builds can read older image records, but older
builds cannot decode V2 descriptors. If your image history contains a V2
descriptor, keep a build that supports it.

Blob RPC was introduced in protocol **6.0**. Prepared-image references require
protocol **14.0** and source SDK **0.14.0**. The versioning specification requires a
major bump unless best-effort skew continuation is deliberately supported.
Blob helpers assume an actual correlated RPC rather than silently ignoring
new messages, so configured extensions with an older major are rejected before
Configure/Ready. New extensions likewise cannot run against a 5.x harness.
Rebuild the harness and configured extension/provider peers against matching
`tau-proto`/`tau-client` revisions before activation. This change does not
activate, publish, deploy, or migrate any external extension automatically.

The shell consumer keeps
their existing provider/model modality and role gates, and must not advertise a
storage-dependent operation on an incompatible or unavailable route.

The governing non-local contract is
[SPEC-shared-blobs](../specs/SPEC-shared-blobs.md).
## Large terminal text pastes

A single paste of at least 8 KiB of normalized UTF-8 becomes a blob.
While an upload runs, the prompt shows `Uploading blob; Ctrl-C to cancel`.
This progress notice disappears on success, failure, or cancellation; failures
still report retry/discard guidance.
CRLF and bare CR become LF before measuring and uploading; no other trimming
occurs. Smaller pastes, including pasted file paths, remain ordinary text.
For large pastes, Tau checks the normalized text on its own, your current
draft, and what your draft would contain after insertion. If any matches a
sensitive command such as `:gccp connect`, Tau shows a local notice, leaves
your draft unchanged, and skips the upload.
The terminal-paste maximum remains 16 MiB. Tau does not read paths or fetch pasted URLs.

During upload, Tau leaves the draft and cursor in place and pauses editing,
submission, history navigation, and draft-switch bindings. Press Ctrl-C to
discard the paste without canceling an agent prompt. If you paste again, Tau
rejects the paste with a busy notice. After a successful upload, Tau inserts an
editable reference in place of the pasted text without submitting the prompt.
The reference shows the uploaded size and normalized-text media hint:
`<tau-blob:FULL_KEY> (size: 8 KiB, mime_type: text/plain;charset=utf-8)`.

On failure the source remains in memory outside the draft: Enter explicitly
retries, Ctrl-C discards. Tau never falls back to submitting the wall of text.
Retries preserve acknowledged upload identity/offset where available; an expired
transfer may require discarding and pasting again. A paste above 16 MiB cannot
upload, but remains retained until discarded. Closing the UI discards local
pending source. Cancellation or a lost result may leave a shared original.
Blobs persist independently of session transcripts, including ephemeral
ones, and these textual references do not pin retention.

Uploads reuse the existing interactive UI transport; there is no extra UI
connection or lifecycle participant. They require harness protocol major 30
and a persistent blob store. A memory-only/older harness reports failure
without inserting the original text.

## Native terminal clipboard pastes

Tau probes DEC private mode 5522 without blocking startup. A terminal advertising
the Kitty OSC5522 clipboard extension can send a MIME offer after a user paste
gesture. Tau enables that mode only after a supported report; unsupported or
unanswered probes retain ordinary bracketed text paste. Mode5522 supersedes
bracketed paste on capable terminals. The opt-in `terminal-responses` feature
of `dpc-tau-crossterm` supplies responses through the existing sole Unix terminal
reader; non-Unix input currently retains the text fallback.

Tau prefers the copied-file bundle described below, followed in order by
`image/png`, UTF-8 `text/plain;charset=utf-8`, and `text/plain` (strictly decoded
as UTF-8). Tau stores PNG bytes as a blob at any size and inserts a reference
like `<tau-blob:FULL_KEY> (size: 12.5 KiB, mime_type: image/png)` into the draft.
No original filename is available. `Paste event` is a permission label, never
a filename hint. Tau applies the normalization and 8 KiB threshold above to
text. MIME claims are hints, not image validation. Other native MIME payloads, such as `audio/mpeg`
and `image/jpeg`, become opaque blobs without UTF-8 conversion or a media
whitelist. URI/file-manager reference formats, portal tokens and selection-control
metadata are not mistaken for original file bytes. Opaque hints retain the media
type/subtype, not request parameters. Tau never dereferences filesystem paths or
`text/uri-list` offers on its execution host.

### Copied files, including over SSH

The matching terminal fork can augment an ordinary paste gesture's native MIME
offer with `application/vnd.tau.files-v1`. Its explicit file-paste configuration
allows **the workstation terminal** to resolve copied local regular files and
capture their bytes at the gesture. Normal symlinks are supported; directories,
devices, network fetching, and cut/deletion effects are not. Remote Tau receives
file bodies through the same OSC5522 stream, including SSH and opted-in tmux
hops, not workstation paths or filesystem authority. Plain URI lists do not
transfer file bodies.

Tau validates the entire completed bundle before uploading any original. There
is no file-extension or media whitelist, archive extraction, execution, automatic
image rendering, or prompt submission. Tau uploads files in order through the
existing blob client. It leaves the draft unchanged until all uploads finish,
then inserts the canonical references together. Each reference shows that file's
body size and sanitized basename, as in
`<tau-blob:FULL_KEY> (size: 2 MiB, filename: report.pdf)`. For unnamed blobs, Tau
shows the MIME hint in place of the filename. Tau stores the supplied filename
and MIME hint as bounded blob metadata. Entries with duplicate names stay separate
and in order; identical bodies with matching metadata share a digest. When
retrying, Tau keeps the exact originals and resumes the unfinished file without
rereading the clipboard or reuploading files it has already finalized.

Grouped prompt insertion is **not atomic blob publication**. Failure or
cancellation can leave already-finalized immutable originals, as with ordinary
blob uploads; no deletion/rollback is promised.

The private v1 MIME encoding uses the **nine-byte** literal `TAUFILES\0`, followed
by an unsigned big-endian 32-bit file count. Each entry has big-endian 16-bit
basename and MIME-hint lengths and a 64-bit body length, then UTF-8 basename,
optional ASCII type/subtype hint, and exact opaque body bytes. Names cannot be
empty, `.` or `..`, or contain separators/control characters. Hint parameters are
not part of this encoding. The declared count and lengths must consume the
encoding exactly; unknown versions, truncation, trailing data, and malformed
metadata are rejected. There is no discretionary sixteen-file limit: framing
and the existing aggregate acquisition bound constrain admission.

The existing 16 MiB acquisition cap includes **all bundle framing and bodies**;
clipboard export has a separate 16 MiB default limit on original bytes,
configurable with `clipboard_export_max_bytes`. General blob storage supports
larger originals. Neither cap is an OSC5522 requirement. Existing fixed
acquisition/upload deadlines still apply, so slow SSH transfers can fail explicitly. Terminal file snapshots are ordinary
bounded filesystem reads, not atomic snapshots or a promise to interrupt a
blocking filesystem syscall.

### Acquisition and terminal ownership

Each read preserves the offer's primary/default location and optional paste
grant, supplies the name `Paste event`, and uses a fresh request ID. Only matching
opening OK, independently decoded DATA chunks, and final DONE admit content.
Inventory is limited to 64 KiB; read chunks to 4096 decoded bytes; complete
content to 16 MiB. These are Tau ingestion bounds, not terminal clipboard
capacity or an immutable clipboard snapshot.

Acquisition freezes the original draft and cursor. Ctrl-C discards acquisition;
it does not cancel an agent prompt. Concurrent pastes report busy; overlapping
unidentified inventories are discarded explicitly rather than mixed. Permission,
unsupported MIME, malformed transfer, and timeout failures discard partial bytes
and leave the draft untouched. Paste again to retry acquisition. Only a completed
source enters the upload retry flow above; Enter never rereads the clipboard.

The probe, MIME offer, and requested read have fixed total deadlines of 1, 10,
and 15 seconds, respectively. Traffic does not extend them, so a slow SSH transfer
can fail even while receiving data. Window focus changes leave enabled native mode,
live probes, and authorized paste intact. If a probe finds no support or times
out, the raw TUI retries when it gains focus, provided native mode is disabled
and no probe, clipboard acquisition, or blocked handoff is pending. This lets
Tau discover native paste in a detached tmux session when a client attaches
and the pane gains focus.
Actual terminal release disables clipboard mode, and
successful terminal resume reprobes. Cancellation does not erase the obligation
to drain already admitted native replies.

Before an editor, picker, or normal interactive quit releases terminal input,
Tau retires its sole input helper and, if native mode was admitted, requires a
fresh, complete OSC5522 dot-metadata reply after mode-off. The two-second decision
budget cancels the operation on missing or invalid proof; it does not hard-cancel
kernel I/O. Tau stays interactive, retains the draft and ordinary queued keys,
and keeps native clipboard mode disabled until a successful explicit retry.
Old queued foreground requests cannot launch later automatically. Unsupported
terminals that never admitted native mode need no metadata fence.
Failed quit sends no quit/detach/shutdown request; retry the original command or
Ctrl-D. Explicit `:quit-force` warns that queued protocol bytes or keys may reach
the shell and cannot guarantee clean shell input. Fatal failures and forced
termination have only best-effort cleanup, not this safe-boundary guarantee.

Discarded or stale IDs never publish partial blobs.
Crossterm's isolated-ESC disambiguation limit is 25 ms: once recognized,
response frames can span reads, but a longer split between initial ESC and its
introducer is not guaranteed to frame as a response.
