import random
import unittest

from itinerary import plan


def exhaustive_plan(legs, src, dst):
    """Small inputs only: enumerate feasible trips and rank their endpoints."""
    if src == dst:
        return []

    def trips(stop, time, total, path):
        if stop == dst:
            yield time, total, len(path), path
            return
        for i, (origin, dest, depart, arrive, fare) in enumerate(legs):
            if origin == stop and depart >= time:
                yield from trips(dest, arrive, total + fare, (*path, i))

    best = min(trips(src, 0, 0, ()), default=None)
    return None if best is None else list(best[3])


class PlanOracle(unittest.TestCase):
    def check_plan(self, legs, src, dst, expected):
        original = legs.copy()
        actual = plan(legs, src, dst)
        self.assertEqual(legs, original, "input legs were modified")
        self.assertEqual(actual, expected, (original, src, dst))


class Core(PlanOracle):
    def test_wait_and_connect_exactly_in_unsorted_input(self):
        legs = [("B", "C", 4, 5, 0), ("C", "D", 8, 9, 0), ("A", "B", 1, 4, 0)]
        self.check_plan(legs, "A", "D", [2, 0, 1])

    def test_cheaper_prefix_cannot_catch_earlier_departure(self):
        legs = [("A", "B", 0, 3, 4), ("A", "B", 1, 5, 0), ("B", "C", 4, 6, 0)]
        self.check_plan(legs, "A", "C", [0, 2])

    def test_no_connection_and_zero_leg_trip(self):
        legs = [("A", "B", 1, 4, 0), ("B", "C", 3, 5, 0)]
        self.check_plan(legs, "A", "C", None)
        self.check_plan(legs, "B", "B", [])


class Ranking(PlanOracle):
    def test_arrival_outranks_price(self):
        legs = [("A", "B", 0, 3, 4), ("A", "B", 1, 5, 0)]
        self.check_plan(legs, "A", "B", [0])

    def test_later_cheaper_prefix_catches_same_transfer(self):
        legs = [("A", "B", 0, 3, 4), ("A", "B", 1, 5, 0), ("B", "C", 5, 6, 0)]
        self.check_plan(legs, "A", "C", [1, 2])

    def test_later_shorter_prefix_catches_same_transfer(self):
        legs = [
            ("A", "X", 0, 1, 0),
            ("X", "B", 1, 2, 0),
            ("A", "B", 2, 4, 0),
            ("B", "C", 4, 5, 0),
        ]
        self.check_plan(legs, "A", "C", [2, 3])

    def test_ties_use_entire_original_index_sequence(self):
        legs = [
            ("A", "Y", 2, 3, 0),
            ("A", "X", 0, 1, 0),
            ("X", "B", 1, 2, 0),
            ("Y", "B", 3, 4, 0),
            ("B", "C", 4, 5, 0),
        ]
        self.check_plan(legs, "A", "C", [0, 3, 4])
        # Equal final arrival, but departure order is not index order.
        legs = [("A", "B", 2, 3, 0), ("A", "B", 1, 3, 0)]
        self.check_plan(legs, "A", "B", [0])

    def test_revisit_loses_to_waiting_at_equal_fare_and_arrival(self):
        legs = [("A", "B", 0, 1, 0), ("B", "A", 1, 2, 0), ("A", "C", 2, 3, 0)]
        self.check_plan(legs, "A", "C", [2])

    def test_small_timetables_against_exhaustive_search(self):
        rng = random.Random(9127)
        stops = "ABCD"
        for _ in range(128):
            legs = []
            for _ in range(rng.randrange(10)):
                origin, dest = rng.sample(stops, 2)
                depart = rng.randrange(6)
                arrive = depart + rng.randrange(1, 4)
                legs.append((origin, dest, depart, arrive, rng.randrange(3)))
            for src in stops:
                for dst in stops:
                    self.check_plan(legs, src, dst, exhaustive_plan(legs, src, dst))


class Branching(PlanOracle):
    def test_many_feasible_trips(self):
        # 2**30 trips without any duplicate legs. Both arrivals can catch
        # both next departures. Earliest arrival wins at the last stage,
        # and original index order breaks ties at every preceding stage.
        legs = [
            (str(stage), str(stage + 1), 2 * stage, 2 * stage + duration, 1)
            for stage in range(30)
            for duration in (1, 2)
        ]
        self.check_plan(legs, "0", "30", list(range(0, 60, 2)))
