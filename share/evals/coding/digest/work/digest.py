from cursor import decode, encode
from expand import visible


def page(source, cursor, limit):
    start_event, resume_slot = decode(cursor)
    event_index = start_event
    rows = []
    while batch := source.fetch(event_index):
        batch_start = event_index
        event_index += len(batch)
        for index, slots in enumerate(batch, start=batch_start):
            for slot, row in visible(slots):
                if index == start_event and slot < resume_slot:
                    continue
                if len(rows) == limit:
                    return rows, encode(event_index, 0)
                rows.append(row)
    return rows, None
