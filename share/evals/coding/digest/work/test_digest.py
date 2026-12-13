import unittest

from digest import page
from source import Source


class DigestTest(unittest.TestCase):
    def test_consecutive_events(self):
        source = Source([["a"], ["b"], ["c"]], batch_size=2)
        self.assertEqual(page(source, None, 5), (["a", "b", "c"], None))

    def test_full_final_page(self):
        source = Source([["a", "b"], [], [None]], batch_size=1)
        self.assertEqual(page(source, None, 2), (["a", "b"], None))

    def test_all_suppressed(self):
        self.assertEqual(page(Source([[None]], 1), None, 1), ([], None))
