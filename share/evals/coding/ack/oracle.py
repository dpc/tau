import itertools
import unittest

from ack import Tracker


class CheckpointOracle(unittest.TestCase):
    def check_offsets(self, last, offsets):
        tracker = Tracker(last)
        seen = set()
        for i, offset in enumerate(offsets):
            seen.add(offset)
            missing = next(n for n in itertools.count(last + 1) if n not in seen)
            self.assertEqual(tracker.ack(offset), missing - 1, (last, offsets, i))

    def test_short_sequences(self):
        # Checking every prefix also covers all the shorter sequences.
        for last in (0, 2, 100):
            domain = range(max(1, last - 1), last + 5)
            for offsets in itertools.product(domain, repeat=5):
                self.check_offsets(last, offsets)

    def test_long_reversed_run(self):
        self.check_offsets(1000, (*range(1300, 1000, -1), 1001, 1301))
