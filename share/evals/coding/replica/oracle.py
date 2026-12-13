import itertools
import random
import unittest

from replica import choose


def exhaustive_choose(n, links):
    """Small inputs only: enumerate incoming links, then check reachability."""
    options = [[] for _ in range(n)]
    for i, (_, child, _) in enumerate(links):
        options[child].append(i)
    best = None
    for selection in itertools.product(*options[1:]):
        reachable = {0}
        while True:
            expanded = reachable | {
                links[i][1] for i in selection if links[i][0] in reachable
            }
            if expanded == reachable:
                break
            reachable = expanded
        if len(reachable) == n:
            rank = (sum(links[i][2] for i in selection), sorted(selection))
            if best is None or rank < best:
                best = rank
    return None if best is None else best[1]


class ReplicaOracle(unittest.TestCase):
    def check_choose(self, n, links, expected):
        original = links.copy()
        actual = choose(n, links)
        self.assertEqual(links, original, "input links were modified")
        self.assertEqual(actual, expected, (n, original))


class Core(ReplicaOracle):
    def test_root_only(self):
        self.check_choose(1, [(0, 0, 0)], [])

    def test_disconnected_cycle_and_isolated_server(self):
        self.check_choose(4, [(0, 1, 0), (2, 3, 0), (3, 2, 0), (3, 1, 0)], None)
        self.check_choose(3, [(0, 1, 0)], None)

    def test_parallel_links_and_exact_large_costs(self):
        big = 2**65
        links = [(0, 1, big + 1), (0, 1, big), (1, 2, big), (2, 0, 0), (2, 2, 0)]
        self.check_choose(3, links, [1, 2])


class Cycles(ReplicaOracle):
    def test_cycle_entry_uses_cost_of_replaced_link(self):
        links = [(2, 1, 8), (1, 2, 2), (0, 1, 10), (0, 2, 5)]
        self.check_choose(3, links, [1, 2])

    def test_nested_cycle(self):
        # The cheapest links for 1 and 2 form a cycle. After merging them,
        # their cheapest entry is from 3, which they already feed.
        links = [(2, 1, 0), (1, 2, 0), (2, 3, 0), (3, 1, 1), (0, 1, 5), (0, 3, 2)]
        self.check_choose(4, links, [1, 3, 5])

    def test_two_disjoint_cycles(self):
        links = [(2, 1, 0), (1, 2, 0), (4, 3, 0), (3, 4, 0), (0, 1, 1), (0, 3, 2)]
        self.check_choose(5, links, [1, 3, 4, 5])


class Ties(ReplicaOracle):
    def test_lexicographic_order_not_index_sum_or_first_entry(self):
        # [0, 4] and [1, 2] both cost 1. [0, 4] wins even though it has
        # the higher index sum and uses the later entry link into the cycle.
        links = [(1, 2, 0), (2, 1, 0), (0, 2, 1), (0, 2, 5), (0, 1, 1)]
        self.check_choose(3, links, [0, 4])

    def test_identical_parallel_links_keep_original_index(self):
        links = [(2, 0, 0), (1, 2, 0), (0, 1, 1), (0, 1, 1)]
        self.check_choose(3, links, [1, 2])


class Differential(ReplicaOracle):
    def test_small_graphs_against_exhaustive_search(self):
        rng = random.Random(9273)
        for n in range(2, 7):
            for sample in range(64):
                links = [
                    (rng.randrange(n), rng.randrange(n), rng.randrange(4))
                    for _ in range(rng.randrange(13))
                ]
                if sample % 2 == 0:
                    # Make half the graphs reachable while still letting
                    # cycles and alternative links affect the optimum.
                    links.extend((rng.randrange(i), i, rng.randrange(4)) for i in range(1, n))
                rng.shuffle(links)
                self.check_choose(n, links, exhaustive_choose(n, links))


class Scaling(ReplicaOracle):
    def test_large_graph_with_many_cycles(self):
        # Each pair needs one cost-1 root link. At equal cost, keep
        # the lower-index half of the pair links.
        links = (
            [(child + 19, child, 0) for child in range(1, 20)]
            + [(child - 19, child, 0) for child in range(20, 39)]
            + [(0, child, 1) for child in range(1, 39)]
        )
        self.check_choose(39, links, [*range(19), *range(57, 76)])

    def test_large_ring_with_root_entries(self):
        # Two choices for each of 35 servers. At least one root link is
        # necessary, and the last one preserves all earlier ring indices.
        ring = [(35 if child == 1 else child - 1, child, 0) for child in range(1, 36)]
        for cost in (1, 0):
            links = ring + [(0, child, cost) for child in range(1, 36)]
            self.check_choose(36, links, [*range(34), 69])
