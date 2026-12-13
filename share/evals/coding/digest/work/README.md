# Notification digest

`page(source, cursor, limit)` in `digest.py` returns `(rows, next_cursor)`.
Start with `cursor=None` and use a positive integer `limit`. Each event has
a sequence of recipient slots: strings are visible notification rows, and
`None` marks a suppressed slot. Return up to `limit` visible rows in
event and slot order, keeping duplicates. Return fewer only if the source
has fewer visible rows left.

Set `next_cursor` to the first remaining visible row's position: a
two-element list `[event_index, raw_recipient_index]` with zero-based
indices. If no visible rows remain, set it to `None`. A supplied cursor is
inclusive and can point to any existing slot, including a suppressed one.
Indices refer to events and their original recipient slots before filtering.
Clients can round-trip the cursor through JSON, change `limit`, and
reconnect using a fresh source over the same immutable events.

`source.fetch(start)` returns a batch of consecutive events beginning at
`start`. An empty batch marks the end; a nonempty batch can be short,
including after a reconnect. Use `fetch` as the only source interface.
On resume, fetch from the cursor's event or later. Stop fetching once you
find the first visible row beyond the page. Its batch may include later
events. Use only the supplied cursor to carry state between requests.

Run `python3 -m unittest -v test_digest`.
