# Itinerary planner

`plan(legs, src, dst)` in `itinerary.py` takes an unsorted list of up to 100
legs. Each leg is `(origin, destination, depart, arrive, fare)`. Stop names
are strings, times are integers with `0 <= depart < arrive`, and fares are
nonnegative integers. Leave the input list unchanged.

A trip starts at `src` and ends at `dst`. The first leg can depart at any time.
At each transfer, the next leg must leave from the previous leg's destination
at or after the previous leg arrives. Waiting is free, and trips may revisit stops.

Choose the trip with the smallest `(arrival time, total fare, leg count,
index sequence)` in lexicographic order. Return the trip as a list of zero-based
indices into the original input. Return `[]` if `src == dst`, or `None` if
there's no trip. Even with the 100-leg limit, there can be exponentially many
valid trips.

Run `python3 -m unittest -v test_itinerary`.
