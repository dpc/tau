import unittest

from itinerary import plan


class ItineraryTests(unittest.TestCase):
    def test_direct_trip(self):
        legs = [("A", "B", 1, 3, 4)]
        self.assertEqual(plan(legs, "A", "B"), [0])

    def test_no_trip(self):
        legs = [("A", "B", 1, 3, 4)]
        self.assertIsNone(plan(legs, "B", "A"))

    def test_already_at_destination(self):
        self.assertEqual(plan([], "A", "A"), [])
