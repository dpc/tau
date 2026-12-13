def choose(n, links):
    incoming = {}
    for i, (parent, child, cost) in enumerate(links):
        if child == 0 or child == parent:
            continue
        candidate = (cost, i)
        if child not in incoming or candidate < incoming[child]:
            incoming[child] = candidate

    if len(incoming) != n - 1:
        return None

    for start in incoming:
        node = start
        seen = set()
        while node != 0:
            if node in seen:
                return None
            seen.add(node)
            node = links[incoming[node][1]][0]

    return sorted(i for _, i in incoming.values())
