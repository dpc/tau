# SPEC-shared-blobs: Shared original-byte blobs

## Record justification

Protocol DTOs, client transfer state, harness admission and filesystem workers,
startup configuration/retention, and extension consumers jointly implement
original-byte identity, authority, durability, and lifetime, so none can own the
complete contract locally.

Blobs bind immutable original bytes and optional filename/media declarations
into one BLAKE3 identity. By default, the selected persistent state root defines
the namespace shared across sessions. Identical bytes and metadata share one
original and age; different metadata produces a different identity rather than
overwriting first- or last-writer hints. Metadata remains a declaration, not media validation.
There is no public overwrite, delete or reference-pin API. Reads are local by default.
Model-facing text names a blob with the canonical Markdown autolink
`<tau-blob:0123456789abcdef01234567>`: exactly 24 lowercase hexadecimal
digits, the first 96 bits of BLAKE3, with no algorithm label. For tool arguments,
prefer the bare 24-digit lowercase hex key. Import, image inspection, image
attachments, and clipboard export also accept the plain
`tau-blob:0123456789abcdef01234567` URI and the Markdown autolink.
Structured tool API results, including export's blob field, use bare keys.
Owned plain-text UI locators use the URI without brackets; prompt and model-facing
Markdown references use the bracketed autolink. This identity is fixed, not a variable abbreviation.
Tool argument structs use the shared `BlobReference` input type. It
deserializes all three spellings to `BlobKey` and serializes a bare key;
the semantic identity does not retain the presentation. Typed blob identity
fields use only bare keys in wire and history serialization. Original tool-call arguments,
including `raw_arguments_json`, retain the supplied text for replay.
Former algorithm-labelled references and full64hex typed keys are rejected.

Private CAS paths retain full BLAKE3 digests as validated, harness-private
`StorageDigest` values. Debug output is redacted; the explicit hex accessor is
for storage joins, not generic notices. Existing objects and protected
aliases need no renaming. Short identities resolve to one unique
full digest across ordinary and protected catalogs; duplicate aliases of that
digest are not ambiguous. Distinct matching digests fail closed, and publication
under the store lock rejects collisions rather than overwriting or aliasing
different bytes. Lookup scans have bounded memory and a two-second decision
budget between filesystem calls. Current typed roots retain their corresponding
physical objects. No physical-store migration is required. Old full-key typed
history does not decode; ordinary textual history is unchanged.

The 96-bit identity targets mostly trusted local development. It makes no new
adversarial-content security claim and adds no algorithm-negotiation mechanism.
Treat a blob key as confidential. If you share it with someone who can use an
authorized reader for the same store, they can read that one original while it
is available. The key does not authorize a tool call, expand the recipient's
role, or enroll a host in a sharing group.

[Optional machine sharing](../docs/sharing.md) applies to admitted known-key
Open and Stat requests in live sessions (including requests through shell
projections) and to standalone `tau blob download`, in both cases at the
standard persistent local root. Tau consults authenticated peers only after a
complete local miss. A standalone download can start an outbound-only worker
without a session. Inbound service requires a live session lease; a download
that joins an already running legacy worker may hold that lease for the duration
of the fetch. Tau can confirm group absence only if every peer returns a
complete negative response. The first verified positive response can supply
the entire original. Each peer resolves inbound requests locally,
including protected aliases. Those requests grant no discovery, mutation or
retention authority.

Each side enforces its own storage policy. Tau preserves the identity scheme
when it publishes a verified copy. The copy enters ordinary local retention and
listing with a fresh local age. Concurrent existing objects must match; Tau
leaves their age unchanged. Cancellation may race with publication. Replay,
internal verification and offline helpers do not depend on peer availability.

Ordinary agent tools and the Blob RPC for configured extensions require a known
key to read a blob and provide no way to list or iterate over the store.
Discovery requires separate privileges, such as access to the authenticated
UI's bounded listing of recent blobs. These limits apply to Tau interfaces;
they do not isolate the store from code with direct filesystem access.
Configured local extensions and cooperative peers remain within the existing
trust boundary, distinct from untrusted Internet ingress.

New uploads use `MetadataV2`: BLAKE3 over ASCII `tau.artifact`, bytes `00 02`,
a deterministic CBOR map, then the raw payload. The map contains text keys
`mime` and `name` with text values. Omit absent fields and include empty
strings. Use definite lengths and the shortest encodings for the CBOR map and
strings. Sort keys bytewise by their encoded bytes (`mime` before `name`).
Adding a future optional field leaves the preimage unchanged when the field is
absent and changes the identity when the field is present. Each metadata value
has a limit of 255 UTF-8 bytes.

The hash has no payload-length input. Producers can initialize the hash with
the metadata before the first payload byte and finish it at EOF, independently
of publication. Transfer size validation still applies to the raw payload.

Upload clients require the returned scheme and metadata to equal their request.
Downloads verify the complete payload using the descriptor's stored scheme:
historical `MetadataV1` includes a payload-length prefix; stored metadata without
an identity uses the legacy payload-only hash. Historical objects keep their
keys without migration. New uploads do not recreate historical keys. Unknown
schemes fail closed. Descriptors, protected aliases, roots and listing preserve
the exact immutable identity.

Persistent ephemeral sessions may explicitly create and read shared blobs.
Consumers must disclose that this persists original bytes independently of
ephemeral transcripts in user-facing documentation or tool guidance. The CLI
paste upload notice is a short, transient progress indicator and need not repeat
that disclosure; [blob documentation](../docs/blobs.md) explains paste
retention. Memory-only harnesses reject blob operations before
persistent root access and perform no blob cleanup. Availability is an
explicit preflight before an expensive producer effect, not a reservation or
proof that a later filesystem write will succeed.

Transfers use separate directed, non-event Blob request/result messages.
Neither original bytes nor transfer bookkeeping enters semantic journals,
interception, generic broadcasts, or debug JSONL. Existing canonical typed
image previews remain inline and independently replayable under
[SPEC-typed-image-tool-results](SPEC-typed-image-tool-results.md); an original
blob never replaces preview or context replay authority.

Shell projection and harness consumption require separate opt-ins. Each hop
uses the projecting shell's session and connection, retains downstream transfer
ownership, and enforces local size limits. It grants known-key reads and puts
without enumeration. Forwarded harnesses use only the selected upstream
namespace, including for internal producers and image verification. They do not
clean local originals or control upstream retention. The root owns retention.
Stream loss retires transfer handles; no hop retries a put automatically.

On their existing connection, authenticated UIs may upload and read known
originals. At the root, they may also query a bounded page of recent originals
from the whole shared store. Exact-session Hello admission captures the session
binding generation; both that authority and transfer connection ownership
remain current for each request. Initial owned stdio and attached socket UIs use the same
admission route; unrelated external peers, probes, and in-memory/non-admitted
clients gain no blob authority. Mutation/deletion authority is not added.
Large terminal pastes upload normalized editor-equivalent UTF-8 and insert
the canonical editable blob reference with a per-use media hint. The UI checks the
normalized paste on its own, the active buffer, and the buffer as it would
look after insertion. If any matches a sensitive command, the UI rejects the
paste locally, leaves the draft unchanged, and skips the upload.
The pending source never enters prompt drafts, history, or event presentation.
Failure retains it for explicit retry/discard without submitting the original
text. Cancellation leaves the original draft unchanged and may leave a
committed shared original.

Validated native clipboard file bundles upload exact original bodies through
the same UI authority, without granting remote path resolution. Per-use filename
and bounded media/name hints become immutable digest metadata, not content
authority. A multi-file
paste inserts its complete reference list only after every original finalizes;
this grouped editor update does not make backing-store publication transactional.
Failure/cancellation may retain finalized predecessors, and explicit retry
resumes retained unfinished transfer state without rereading the clipboard.

UI discovery ranks validated metadata by latest explicit put, descending, with
full-key ties ascending. Prefix filtering precedes the page limit. A scan
returns a complete advisory top-N page or fails, never presents an incomplete
traversal as globally recent. Discovery is off-loop, bounded in retained memory
and decision time, revocable on disconnect, and does not renew retention.
Listing returns stored metadata only, without reading or classifying payload
headers. Completion displays recorded MIME when present and omits it otherwise.

Clipboard export is an explicit UI-local operation. The consumer verifies the
complete original size/digest and closes its read before admitting terminal
output. It preserves bytes under an explicit per-use media declaration or
conservative local inference, including generic binary fallback. This does not
validate media; ordinary raw writes do not create desktop files. Copied-file
intent (explicit or inferred for non-image binary originals) instead sends a
count-one bundle through a dedicated terminal
packet family, never by interpreting a private MIME on the raw-write path.
The terminal owns local staging and native copied-file publication; success
acknowledges an offer, not a destination paste. Staged files have hard one-hour
validity, not indefinite clipboard-manager retention.
Export uses the sole terminal writer,
one bounded packet at a time, and requires a correlated native acknowledgment;
permission denial never triggers a different clipboard protocol. Lifecycle
revocation prevents later packet admission, including commit, but cannot retract
an already admitted packet. A lost acknowledgment or cancellation racing commit
has an unknown native outcome. No clipboard bytes or control payloads enter
semantic history or diagnostic logs.

The startup `blob_limits.stored_bytes` policy defaults to 32 MiB, bounded by
a 512 MiB protocol object ceiling. Expanded directory content has an independent
`expanded_bytes` policy with the same default and ceiling.
Configure propagates the accepted policy to consumers; store Begin/Open and
consumer allocation admission enforce it independently. Raw chunks remain 1 MiB,
with the complete encoded frame bounded separately in both directions. A bounded
off-loop worker owns filesystem I/O. Blob response retention remains bounded
through writer acknowledgement or retirement; egress overflow disconnects only
the affected recipient. Ordinary semantic event publication retains its existing
independent lag policy.
Uploads and reads have finite non-renewable lifetimes and connection ownership;
write chunks acknowledge accepted bytes, accepting only
next offsets or identical retransmissions. Active read transfers hold stable
cross-process coordination so cleanup skips them. Stat alone does not pin.
Consumers verify original size and digest before use; a digest proves equality,
not provenance, safe content, or media validity.

Directory exports use a standard tar+zstd codec in-process, shared with other
producers and without custom framing. Immutable `application/vnd.tau.directory`
metadata selects directory import; it does not establish archive validity.
Key-only import verifies the full stored original and metadata, then validates
and extracts regular files and directories into private staging. Ordinary archive
file exports remain files even when their bytes match a directory blob.
Unsafe paths, links, special entries, exceeded limits and malformed/trailing
streams fail closed with staging cleanup. Returned files are non-executable.
Directory traversal does not follow symlinks; existing top-level regular-file
symlink exports remain supported. The encoder uses sorted paths, normalized
metadata and fixed settings for repeatable bytes within an encoder version,
without cross-version canonicalization or filesystem snapshot semantics.
Blob transfer bytes remain outside event logs.

External file presentation preserves original bytes and safe explicit names.
For directory filenames, append `.tar.zst` to the recorded basename or a safe
generated fallback; leave stored metadata unchanged. Regular file presentation
preserves safe recorded filenames. Without a usable recorded filename, both
imports and copied files can use known media suffixes without changing blob
identity; copied files use a timestamp from the export operation, not the
blob's stored metadata.

Finalization publishes complete originals and explicit metadata atomically,
synchronizing files and publication directories before a successful descriptor.
An upload ID belongs to its live connection. The harness consumes the ID as
soon as publication starts. Finalize returns `Unavailable` if the harness
has consumed the ID, the owning connection has closed, or the upload has expired.
That also applies after restart, including to IDs in legacy receipts.
A matching `Busy` reply means the harness refused the RPC and left the transfer
state unchanged. While the transfer is live, the client can retry that RPC with
a fresh request ID. The client can also resend an identical Write while its
upload ID is live. A lost Finalize reply
may mean the harness published the original. To repeat an export, send a fresh
Begin and reuse the available original bytes without rerunning the producer.
Uploading the same bytes and immutable metadata returns the same descriptor
and renews shared age without rewriting the original.
Cancellation, disconnect, response loss, or an unsuccessful sync may leave a
committed orphan. No blob-plus-tool-journal transaction or exactly-once producer
effect is claimed.

`blob_retention: null` disables age-based original cleanup, not storage.
Enabled retention uses the existing positive integral single-unit duration
grammar and last successful new explicit put/export metadata. Reads, imports,
sharing, and replay do not renew age. Clock rollback cannot decrease a
duplicate's age timestamp; future timestamps and malformed metadata
are retained rather than replaced by file mtime or epoch zero. Session and agent
deletion do not delete shared objects.

Startup cleanup is opportunistic, not a hard TTL. It revalidates age under the
same stable cross-process coordination as finalization, durably detaches before
recursive removal, and recovers prior detached staging. Ordinary textual references do not pin
originals; a later read may be unavailable even while a transcript preserves
its digest. A later put restores the same key only if the bytes, metadata, and
identity scheme match.
Processes sharing a root should use consistent retention settings: any enabled
cleaner may apply its own configured policy.

Generic corruption notices expose only closed bookkeeping categories, never
object paths or digest components. Those paths would otherwise grant known-key
read authority for prepared images. Detailed storage inspection remains an
explicit local operator action, not a generic notice or diagnostic projection.

### Prepared images and legacy transcript retention

A durable image result records the prepared blob's descriptor without pinning
the blob. Ordinary shared-blob cleanup can remove the bytes while the journal
continues to replay. `Open` returns `NotFound` only after it confirms the blob
is absent from both local catalogs and, if sharing is enabled, the peer lookup
confirms absence too. A damaged object or failed lookup does not establish
absence.

Ordinary and protected object metadata (`meta.cbor`) and per-agent manifests
(`roots.cbor`) use version 0. Tau falls back to the corresponding JSON record
only if the CBOR record is absent. Read-only operations leave the JSON record
untouched. Before changing age or adding roots, Tau holds the exclusive store
lock, publishes and syncs the validated record in CBOR without changing its
contents, and durably retires the JSON record. Stop all older writers before
upgrading: mixed-version access can lose renewals or roots.
See [GATE-no-backward-compatibility](GATE-no-backward-compatibility.md).

Existing transcript roots from older harnesses protect their bytes until
whole-history deletion. New image results neither create roots nor migrate
existing ones.

Protected bytes have a private hardlink alias within the same CAS and key
namespace. The audited older cleaners only traverse ordinary objects, transfer
operations, and cleanup staging; their canonical detach/unlink cannot remove
the protected inode. Published data is immutable: writers must never truncate or
mutate it in place. Older duplicate uploads replace only ordinary age metadata;
an older upload after ordinary deletion may create another inode for the same
digest.

Known-key reads can fall back to a protected alias when the ordinary object is
absent. Corrupt ordinary metadata does not authorize silent repair or replacement.
Consumers still verify the complete bytes. Private aliases are not extra UI
catalog entries: an ordinary entry expired by an older cleaner can disappear
from discovery while its exact bytes remain available for retained history.
Reads and rooting do not renew age. New explicit puts renew existing aliases;
older writers know only ordinary metadata, so a protected-only alias retains
its last known explicit-put timestamp, not a reconstructed later put time.

Cleanup must finish a bounded, complete root scan before deleting any candidate
object or alias. Detectably missing expected metadata, malformed authority, read failures, and scan-budget
exhaustion preserve candidates rather than interpreting a partial scan as an
empty set.
Filesystem calls themselves do not acquire a hard deadline from the scan budget.
Whole-transcript deletion releases roots only after staged history removal and
its directory sync succeed. Compaction, unload, and cache eviction do not release
roots. Ambiguous deletion or failed release may leave conservative orphan roots.
Unpinning returns bytes to ordinary age policy, not immediate erasure; retention
disabled means unrooted objects may remain indefinitely.

Backups that use this foundation must preserve the selected CAS, its protected
objects and root registry alongside agent history. Restore protection before
allowing cleanup or referenced-history use; a journal-only backup cannot retain
the bytes of reference-bearing records. This is cooperative filesystem
crash consistency, not tamper detection: arbitrary loss of a whole owner directory
(or both the registry and its marker) cannot be distinguished from absent roots.
Partial backups or independently deleted metadata subtrees are not safe cleanup
inputs; restore the complete registry, rather than treating absent owners as an
authoritative empty set.

The shell `blob_export` consumer reads one bounded local regular file using its
ordinary remembered-workdir filesystem authority and performs a new explicit
upload. Its model-facing result exposes only kind and bare blob key.
Export persists the bounded basename and the explicit file MIME override, or the
MIME inferred from a known extension. Directory bundles record their fixed MIME.
Shell `blob_import` normalizes a bare key, plain URI, or Markdown autolink, verifies the complete
download, and returns kind, private path, payload size and recorded MIME when
present. A safe filename becomes a mode-0600 child inside a fresh mode-0700
`tau-blob-*` directory. Missing, unsafe or unusable filenames fall back to a
generic private file with a media-based suffix. The returned file kind/path is
separate from ownership of its private parent, which is removed on failure or
cancellation before successful result publication. Directory extraction layout
remains unchanged.
These tools never expose harness store paths or original bytes through
model text; import and inspection do not renew age.

The protocol revision follows
[SPEC-extension-protocol-versioning](SPEC-extension-protocol-versioning.md).
Detailed helper usage and finite implementation bounds live in
[blob transfers](../docs/blobs.md).
