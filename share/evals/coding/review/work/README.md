# Stream replay

Events are pairs `[stream, sequence]`. A stream is a nonempty string and its
sequence is a nonnegative integer. Sequence numbers are assigned independently
by each stream. `collect(events)` removes replays and retains the first
occurrence of each event in input order.
