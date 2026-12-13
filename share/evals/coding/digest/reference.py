from cursor import decode, encode
from expand import visible


def page(source, cursor, limit):
    event_index, resume_slot = decode(cursor)
    rows = []
    while batch := source.fetch(event_index):
        for slots in batch:
            for slot, row in visible(slots):
                if slot < resume_slot:
                    continue
                if len(rows) == limit:
                    return rows, encode(event_index, slot)
                rows.append(row)
            event_index += 1
            resume_slot = 0
    return rows, None
