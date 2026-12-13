import unittest

from replica import choose


class ReplicaTests(unittest.TestCase):
    def test_selects_a_chain(self):
        links = [(1, 2, 1), (0, 2, 8), (0, 1, 3)]
        self.assertEqual(choose(3, links), [0, 2])

    def test_server_has_no_incoming_link(self):
        self.assertIsNone(choose(3, [(0, 1, 1)]))

    def test_only_the_root(self):
        self.assertEqual(choose(1, []), [])
