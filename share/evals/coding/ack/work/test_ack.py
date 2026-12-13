import unittest

from ack import Tracker


class TrackerTests(unittest.TestCase):
    def test_sequential_delivery(self):
        tracker = Tracker(0)
        self.assertEqual([tracker.ack(n) for n in (1, 2, 3)], [1, 2, 3])

    def test_waits_for_a_gap(self):
        tracker = Tracker(4)
        self.assertEqual(tracker.ack(6), 4)
