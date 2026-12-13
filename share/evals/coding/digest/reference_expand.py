def visible(slots):
    return ((slot, row) for slot, row in enumerate(slots) if row is not None)
