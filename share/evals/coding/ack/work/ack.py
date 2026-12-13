import heapq


class Tracker:
    def __init__(self, last):
        self.last = last
        self.pending = []

    def ack(self, n):
        heapq.heappush(self.pending, n)
        if self.pending[0] == self.last + 1:
            self.last = heapq.heappop(self.pending)
        return self.last
