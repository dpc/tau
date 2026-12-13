import itertools
import json
import unittest

from digest import page


class SourceSpy:
    def __init__(self, events, batch_sizes):
        self._events = events
        self._sizes = itertools.cycle(batch_sizes)
        self.reads = []

    def fetch(self, start):
        batch = self._events[start : start + next(self._sizes)]
        self.reads.append((start, len(batch)))
        return batch


def flatten(events):
    return [
        ([i, j], row)
        for i, event in enumerate(events)
        for j, row in enumerate(event)
        if row is not None
    ]


class DigestOracle(unittest.TestCase):
    def check_page(self, events, cursor, limit, batch_sizes):
        source = SourceSpy(events, batch_sizes)
        available = [entry for entry in flatten(events) if cursor is None or entry[0] >= cursor]
        expected_rows = [row for _, row in available[:limit]]
        expected_cursor = available[limit][0] if len(available) > limit else None
        rows, next_cursor = page(source, cursor, limit)
        self.assertEqual((rows, next_cursor), (expected_rows, expected_cursor))
        return next_cursor, source.reads


class Core(DigestOracle):
    def test_empty_or_complete_page(self):
        for events in ([], [[], [None, None], []], [["a", "a"], [], ["b"], [None]]):
            with self.subTest(events=events):
                self.check_page(events, None, 3, (2, 1))

    def test_lookahead_inside_prefetched_batch(self):
        self.check_page([["a", "b"], ["a"], ["c"]], None, 1, (3,))


class Resume(DigestOracle):
    def test_reconnecting_at_every_page(self):
        domain = [[], [None], ["a"], [None, None, "a", None, "a"], ["b", None, "c"]]
        for events in itertools.product(domain, repeat=3):
            with self.subTest(events=events):
                cursor = None
                for limit, batch_sizes in zip(
                    itertools.cycle((1, 2, 3)), itertools.cycle(((3, 1), (1, 2), (2,)))
                ):
                    cursor, _ = self.check_page(events, cursor, limit, batch_sizes)
                    if cursor is None:
                        break
                    cursor = json.loads(json.dumps(cursor))

    def test_externally_issued_cursor_at_suppressed_slot(self):
        events = [["old"], [None, "before", None, "first"], [], ["next", None, "last"]]
        self.check_page(events, [1, 2], 1, (1, 3))
        self.check_page(events, [1, 2], 2, (3, 1))
        self.check_page(events, [3, 1], 3, (1,))


class Reads(DigestOracle):
    def test_seek_and_stop_in_lookahead_batch(self):
        events = [["earlier"]] * 60 + [["start"], [], [None], [None, "lookahead"]]
        events += [["later"]] * 80
        for cursor in (None, [60, 0]):
            with self.subTest(cursor=cursor):
                first_event = 0 if cursor is None else cursor[0]
                limit = 61 if cursor is None else 1
                next_cursor, reads = self.check_page(events, cursor, limit, (3, 2))
                self.assertTrue(all(start >= first_event for start, _ in reads), reads)
                lookahead_event = next_cursor[0]
                containing = next(
                    (i for i, (start, size) in enumerate(reads)
                     if start <= lookahead_event < start + size),
                    None,
                )
                self.assertEqual(containing, len(reads) - 1, reads)
