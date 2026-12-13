# Replication trees

`choose(n, links)` in `replica.py` takes a server count (`1 <= n <= 40`)
and an unsorted list of up to 120 directed links. Server numbers range from
`0` through `n - 1`. Each link is `(parent, child, cost)`, with a nonnegative
integer cost. The list can include parallel links, self-links, and links
into server 0. Leave the input list unchanged.

Choose exactly `n - 1` links. Server 0 is the root and must have no incoming
link. Each other server must have exactly one incoming link. Starting at
server 0, you must be able to reach every server by following the selected
links from parent to child.

Minimize the sum of the selected link costs. Return the selected links as a
sorted list of zero-based indices into the original input. If several trees
share the minimum cost, return the lexicographically smallest of their
sorted lists. Return `None` if no valid tree exists. For `n == 1`, return
`[]`. The number of possible selections can be exponential even within the
input bounds.

Run `python3 -m unittest -v test_replica`.
