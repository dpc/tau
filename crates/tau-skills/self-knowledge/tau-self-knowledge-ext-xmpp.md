---
name: tau-self-knowledge-ext-xmpp
description: Use for the separately installed XMPP bridge std-xmpp, its disabled default, trusted extension boundary, and owning configuration documentation.
advertise: false
---

# XMPP bridge

`std-xmpp` is disabled by default. Install the flake's `tau-ext-xmpp` package on
`PATH` and enable the instance, for example `TAU_ENABLE_EXTENSIONS=std-xmpp tau`.
Tau supervises it over stdio but bundles neither executable nor source.
Its empty Tau default config supplies no account, room or gateway settings.

For Tau protocol 27.0, rebuild with registry `dpc-tau-client`/`dpc-tau-proto`
pinned to exactly `=0.42.0`. Update the extension with the harness before
separately authorized activation. Older-protocol binaries fail before
configuration.

Tau owns secret delivery, instance state, publisher identity, prefixes, role policy
and supervision. The standalone project owns XMPP configuration and lifecycle;
consult it rather than guessing settings. The extension is trusted local code,
not a sandbox; external messages remain untrusted content.

## Archive search

Default-off `xmpp_search(text?, start?, end?, cursor?)` reads one MAM v2 page
from the agent's active registered MUC room. It cannot select another JID;
direct-resource mode is unsupported. The operator must separately
enable `allow_archive_queries` (default false), acknowledging possible server
lazy-enable effects. Search does not join rooms, change archive preferences or
validate live archives automatically.

`text` is a case-sensitive literal substring; empty text matches all admitted
records in the page. `start` and `end` are inclusive RFC3339 archive times.
Historical authors need archive real-JID evidence matched to `allowed_jids`,
not today's nickname roster. Explicit `trust_muc_membership` permits hidden
identities but never overrides a known disallowed real JID.

See `tau-self-knowledge-artifacts` for the full `tau.search.v1` artifact and
import/jq workflow. Preview caps are 20 rows, 500 text scalars and less than
16 KiB. One producer admits at most 50 records and two remote requests within
15 seconds including queue/publication. The 1 MiB artifact ceiling is clamped
to startup storage policy. Oversized indivisible pages fail.
Post-parse limits do not hard-bound raw XML allocation or network bytes.

Continue with unchanged filters after the last scanned record. Cursors bind
room, query and registration lease, expire after five minutes or restart, and
retain at most 64 entries. Null cursor does not prove exhaustion. Retention,
visibility, historical-author exclusions and changing archives limit coverage;
attachments are not fetched. Server MAM support and retention remain unprobed.
Source support does not establish publication, activation or live coverage.

## Reply context

The producer may attach a bounded descriptive XEP-0461 relation beside the exact
selected body, leaving sender-written fallback quotes unchanged. `to` identifies
the parent author, not a destination; a MUC occupant need not equal the room.
`xmpp-reply-description:` is an opaque conversation/author/message locator, not
tool authority. Optional resource/nickname labels remain untrusted.

The renderer puts relation metadata in `message`, without an empty
`quoted_message`. It neither receives separate parent content nor fetches it.
Malformed/oversized optional context is omitted or reduced rather than invalidating
the admitted body. The combined cap is `min(configured max_message_bytes, 131072)`,
including at most 4,096 context bytes and 2,048 encoded bytes per quoted value.

Parent changes do not refresh published context. This adds no edit/delete
ingestion, ACK-backed delivery queue, routes or permissions. Older producers may
append textual context instead.

See `docs/extensions.md#xmpp` for the owning-project pointer and
`tau-self-knowledge-debugging-extensions` for startup/log diagnosis.
