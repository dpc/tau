"""Efficient reference for offline grader checks, not part of the trial."""

from dataclasses import dataclass


@dataclass
class Link:
    parent: object
    child: object
    weight: int
    index: int
    previous: "Link | None" = None


def find_cycle(nodes, incoming):
    finished = {0}
    for start in nodes:
        path = set()
        node = start
        while node not in finished:
            if node in path:
                cycle = {node}
                parent = incoming[node].parent
                while parent != node:
                    cycle.add(parent)
                    parent = incoming[parent].parent
                return cycle
            path.add(node)
            node = incoming[node].parent
        finished.update(path)
    return None


def minimum(nodes, links):
    """Contract one cheapest-incoming cycle at a time (Edmonds, 1967)."""
    incoming = {}
    for link in links:
        if link.child == 0 or link.child == link.parent:
            continue
        if link.child not in incoming or link.weight < incoming[link.child].weight:
            incoming[link.child] = link
    if len(incoming) != len(nodes) - 1:
        return None

    cycle = find_cycle(nodes, incoming)
    if cycle is None:
        return list(incoming.values())

    merged = object()
    reduced = []
    for link in links:
        parent = merged if link.parent in cycle else link.parent
        child = merged if link.child in cycle else link.child
        if parent == child:
            continue
        # Entering the cycle at child replaces its cheapest incoming link.
        weight = link.weight - incoming[link.child].weight if child == merged else link.weight
        reduced.append(Link(parent, child, weight, link.index, link))

    tree = minimum((nodes - cycle) | {merged}, reduced)
    if tree is None:
        return None
    expanded = [link.previous for link in tree]
    entry = next(link.child for link in expanded if link.child in cycle)
    return expanded + [incoming[node] for node in cycle if node != entry]


def choose(n, links):
    # Cost outweighs all index bits combined. Among equal-cost trees,
    # retaining the smallest differing index gives the largest mask.
    m = len(links)
    weighted = [
        Link(parent, child, (cost << m) - (1 << (m - 1 - i)), i)
        for i, (parent, child, cost) in enumerate(links)
    ]
    tree = minimum(set(range(n)), weighted)
    return None if tree is None else sorted(link.index for link in tree)
