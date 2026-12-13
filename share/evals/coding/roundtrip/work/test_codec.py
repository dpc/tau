import unittest

from codec import Diagnostic, dumps, loads


class CodecTests(unittest.TestCase):
    def test_round_trip_message(self):
        original = Diagnostic("job failed")
        self.assertEqual(loads(dumps(original)), original)
