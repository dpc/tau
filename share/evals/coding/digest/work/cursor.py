def decode(cursor):
    if cursor is None:
        return 0, 0
    event_index, recipient_index = cursor
    return event_index, recipient_index


def encode(event_index, recipient_index):
    return [event_index, recipient_index]
