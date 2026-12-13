# Consumer checkpoints

`Tracker(last)` in `ack.py` starts at the committed offset `last`, a nonnegative
integer. Call `tracker.ack(n)` with a positive integer offset. Each call returns
the greatest offset through which all work has been acknowledged. Count offsets
at or below `last` as already acknowledged.

Remember acknowledgments beyond a gap, but advance the checkpoint only when all
intervening offsets have been acknowledged. Acknowledging an offset again or
acknowledging one at or below the checkpoint leaves it unchanged. Starting at
4, calls with `6, 6, 5, 7` return `4, 4, 6, 7`.

Run `python3 -m unittest -v test_ack`.
