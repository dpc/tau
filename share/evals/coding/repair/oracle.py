import itertools
import unittest

from spans import subtract


def normalize(points):
    runs = []
    for point in sorted(points):
        if runs and runs[-1][1] == point:
            runs[-1] = (runs[-1][0], point + 1)
        else:
            runs.append((point, point + 1))
    return runs


class CoverageOracle(unittest.TestCase):
    def test_subtract_matches_pointwise_coverage(self):
        domain = range(-3, 4)
        for mask in itertools.product((False, True), repeat=len(domain)):
            covered = {point for point, keep in zip(domain, mask) if keep}
            original = normalize(covered)
            for start, end in itertools.product(range(-4, 6), repeat=2):
                spans = list(original)
                expected = normalize(covered.difference(range(start, end)))
                self.assertEqual(subtract(spans, start, end), expected, (spans, start, end))
                self.assertEqual(spans, original, "input was mutated")
