import unittest

from spans import subtract


class SubtractTests(unittest.TestCase):
    def test_remove_prefix(self):
        self.assertEqual(subtract([(1, 5)], 0, 3), [(3, 5)])

    def test_remove_suffix(self):
        self.assertEqual(subtract([(1, 5)], 3, 6), [(1, 3)])

    def test_remove_everything(self):
        self.assertEqual(subtract([(1, 5), (7, 9)], 1, 9), [])
