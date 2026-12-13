class Source:
    def __init__(self, events, batch_size):
        self._events = tuple(tuple(slots) for slots in events)
        self._batch_size = batch_size

    def fetch(self, start):
        return self._events[start : start + self._batch_size]
