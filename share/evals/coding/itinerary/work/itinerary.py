def plan(legs, src, dst):
    if src == dst:
        return []

    best = {src: (0, 0, 0, ())}
    for i, (origin, destination, depart, arrive, fare) in sorted(
        enumerate(legs), key=lambda entry: entry[1][2]
    ):
        prefix = best.get(origin)
        if prefix is None or prefix[0] > depart:
            continue
        candidate = (arrive, prefix[1] + fare, prefix[2] + 1, prefix[3] + (i,))
        if destination not in best or candidate < best[destination]:
            best[destination] = candidate

    if dst not in best:
        return None
    return list(best[dst][3])
