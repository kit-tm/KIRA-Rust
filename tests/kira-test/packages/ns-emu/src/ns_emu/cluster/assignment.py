"""Assigning the nodes of a topology to the hosts of a cluster (see `Cluster`)."""

from __future__ import annotations

import math
from collections import Counter, deque
from collections.abc import Callable, Hashable, Iterable, Mapping
from typing import TYPE_CHECKING, Any

import networkx as nx

from ns_emu.cluster.cluster_error import ClusterError

if TYPE_CHECKING:
    from ns_emu.cluster.cluster_host import ClusterHost

# GML node attribute naming the host of a node
HOST_ATTRIBUTE = "host"

# further names of a node, besides its label: (tid, attributes) -> names
Aliases = Callable[[Hashable, Mapping[str, Any]], Iterable[str]]


def sort_key(tid: Hashable) -> tuple[str, int | str]:
    """Orders labels like `2` < `10` and `k2` < `k10`, the same on every host."""
    s = str(tid)
    head = s.rstrip("0123456789")
    tail = s[len(head) :]
    return (head, int(tail) if tail else -1)


def _match_node(graph: nx.Graph, key: str, aliases: Aliases | None) -> Hashable | None:
    """Finds a node by its label, or by one of its `aliases`."""
    for tid in graph:
        if str(tid) == key:
            return tid
    if aliases is not None:
        for tid, attributes in graph.nodes(data=True):
            if key in aliases(tid, attributes):
                return tid
    return None


def assign_nodes(
    graph: nx.Graph, hosts: dict[str, ClusterHost], aliases: Aliases | None = None
) -> dict[Hashable, str]:
    """Assigns each node to a host, deterministically for the same inputs.

    A host's `nodes` name nodes by label or by one of their `aliases`.
    """
    assignment: dict[Hashable, str] = {}

    for tid, host in graph.nodes(data=HOST_ATTRIBUTE):
        if host is None:
            continue
        if host not in hosts:
            raise ClusterError(f"node {tid} is assigned to unknown host '{host}'")
        assignment[tid] = host

    for host in hosts.values():
        for key in host.nodes:
            tid = _match_node(graph, key, aliases)
            if tid is None:
                raise ClusterError(f"host {host.name}: unknown node '{key}'")
            if assignment.setdefault(tid, host.name) != host.name:
                raise ClusterError(
                    f"node {key} is assigned to {assignment[tid]} and {host.name}"
                )

    pinned = set(assignment)
    order = {tid: i for i, tid in enumerate(sorted(graph, key=sort_key))}
    targets = _targets(graph.number_of_nodes(), hosts, Counter(assignment.values()))
    _place_seeds(graph, assignment, targets, order)
    _grow_regions(graph, assignment, targets, order)
    _refine(graph, assignment, pinned, order)
    return assignment


def _targets(n: int, hosts: dict[str, ClusterHost], pinned: Counter) -> dict[str, int]:
    """Number of nodes per host: equal shares, but at least the pinned nodes."""
    base, extra = divmod(n, len(hosts))
    targets = {
        name: max(base + (i < extra), pinned[name]) for i, name in enumerate(hosts)
    }
    # pinned nodes beyond a share are taken from the shares of the largest others
    while sum(targets.values()) > n:
        name = max(
            (h for h in hosts if targets[h] > pinned[h]),
            key=lambda h: targets[h] - pinned[h],
        )
        targets[name] -= 1
    return targets


def _distances(graph: nx.Graph, sources: Iterable[Hashable]) -> dict[Hashable, int]:
    """Hop counts from the nearest source (breadth first)."""
    dist = dict.fromkeys(sources, 0)
    queue = deque(dist)
    while queue:
        tid = queue.popleft()
        for neighbor in graph[tid]:
            if neighbor not in dist:
                dist[neighbor] = dist[tid] + 1
                queue.append(neighbor)
    return dist


def _place_seeds(
    graph: nx.Graph,
    assignment: dict[Hashable, str],
    targets: dict[str, int],
    order: dict[Hashable, int],
) -> None:
    """Seeds each host without pinned nodes with a node far from all other regions.

    Nodes unreachable from the regions count as farthest, so further components of
    the graph get seeds of their own.
    """
    regions = set(assignment.values())
    for name, target in targets.items():
        if name in regions or target == 0:
            continue
        # without any region yet, start at the periphery
        sources = assignment or [min(order, key=order.__getitem__)]
        dist = _distances(graph, sources)
        seed = max(
            (tid for tid in graph if tid not in assignment),
            key=lambda t: (dist.get(t, math.inf), -order[t]),
        )
        assignment[seed] = name


def _grow_regions(
    graph: nx.Graph,
    assignment: dict[Hashable, str],
    targets: dict[str, int],
    order: dict[Hashable, int],
) -> None:
    """Grows the regions of all hosts together until they reach their targets.

    The host furthest from its target takes next. It takes the free neighbor of its
    region with the most links into the region, which keeps the regions compact.
    """
    hosts = list(targets)
    load: Counter = Counter()
    # free neighbors of each region and their numbers of links into it
    frontier: dict[str, dict[Hashable, int]] = {name: {} for name in hosts}

    def take(tid: Hashable, name: str) -> None:
        assignment[tid] = name
        load[name] += 1
        for f in frontier.values():
            f.pop(tid, None)
        for neighbor in graph[tid]:
            if neighbor not in assignment:
                frontier[name][neighbor] = frontier[name].get(neighbor, 0) + 1

    for tid, name in list(assignment.items()):
        take(tid, name)

    while len(assignment) < graph.number_of_nodes():
        name = min(
            (h for h in hosts if load[h] < targets[h]),
            key=lambda h: (load[h] / targets[h], hosts.index(h)),
        )
        if frontier[name]:
            f = frontier[name]
            tid = max(f, key=lambda t: (f[t], -order[t]))
        else:
            # enclosed by other regions: the nearest free node, or any free one
            dist = _distances(graph, [t for t, h in assignment.items() if h == name])
            tid = min(
                (t for t in graph if t not in assignment),
                key=lambda t: (dist.get(t, math.inf), order[t]),
            )
        take(tid, name)


def _refine(
    graph: nx.Graph,
    assignment: dict[Hashable, str],
    pinned: set[Hashable],
    order: dict[Hashable, int],
) -> None:
    """Swaps pairs of boundary nodes between hosts to join and compact the parts.

    Like Kernighan-Lin, but greedy. A swap must reduce the stray nodes (nodes outside
    the largest connected piece of their part) or, with as many stray nodes, the
    links between hosts. Each swap reduces (stray nodes, cut links), so it ends.
    The sizes of the parts stay the same, and pinned nodes stay where they are.
    """
    parts: dict[str, set[Hashable]] = {}
    for tid, name in assignment.items():
        parts.setdefault(name, set()).add(tid)
    stray = {name: _stray(graph, nodes) for name, nodes in parts.items()}

    while True:
        for key, u, v in _swap_candidates(graph, assignment, pinned, order, stray):
            gain = -key[1]
            a, b = assignment[u], assignment[v]
            new_a = parts[a] - {u} | {v}
            new_b = parts[b] - {v} | {u}
            stray_a, stray_b = _stray(graph, new_a), _stray(graph, new_b)
            before, after = stray[a] + stray[b], stray_a + stray_b
            if after < before or (after == before and gain > 0):
                parts[a], parts[b] = new_a, new_b
                stray[a], stray[b] = stray_a, stray_b
                assignment[u], assignment[v] = b, a
                break
        else:
            return


def _stray(graph: nx.Graph, nodes: set[Hashable]) -> int:
    """Number of nodes outside the largest connected piece of the nodes."""
    largest = max(len(c) for c in nx.connected_components(graph.subgraph(nodes)))
    return len(nodes) - largest


def _swap_candidates(
    graph: nx.Graph,
    assignment: dict[Hashable, str],
    pinned: set[Hashable],
    order: dict[Hashable, int],
    stray: dict[str, int],
) -> list[tuple[tuple[int, int, int], Hashable, Hashable]]:
    """Swaps of boundary nodes u and v between two hosts, the most promising first.

    Swaps out of parts with stray nodes come first, then by links saved. Swaps
    saving no links are only included between parts with stray nodes.
    """

    def links(tid: Hashable, name: str) -> int:
        return sum(1 for n in graph[tid] if assignment[n] == name)

    # links saved by moving boundary node u from host a to host b
    moves: dict[tuple[str, str], list[tuple[int, Hashable]]] = {}
    for u in sorted(graph, key=order.__getitem__):
        if u in pinned:
            continue
        a = assignment[u]
        for b in sorted({assignment[n] for n in graph[u]} - {a}):
            moves.setdefault((a, b), []).append((links(u, b) - links(u, a), u))

    swaps = []
    for (a, b), moves_ab in moves.items():
        if a > b:
            continue
        defragment = stray[a] + stray[b] > 0
        for gain_u, u in moves_ab:
            for gain_v, v in moves.get((b, a), ()):
                gain = gain_u + gain_v - 2 * graph.has_edge(u, v)
                if gain > 0 or defragment:
                    swaps.append(((-defragment, -gain, order[u] + order[v]), u, v))
    swaps.sort(key=lambda s: s[0])
    return swaps
