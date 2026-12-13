# Coverage intervals

`subtract(spans, start, end)` returns the covered integer ranges after removing
the half-open interval `[start, end)`. Inputs are sorted, disjoint half-open
spans with no empty spans or adjacent pairs. An empty or reversed removal
has no effect. Preserve the order and normalization of the result, and leave
the input unchanged.

Run `python3 -m unittest -v`.
