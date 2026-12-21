"""The VXLAN links between hosts, numbered the same on every host."""

from collections.abc import Hashable

import networkx as nx

from ns_emu.cluster.assignment import sort_key


def vxlan_ifname(vni: int) -> str:
    return f"kvx{vni}"  # at most 11 characters of the 15 Linux allows


def cross_host_edges(
    graph: nx.Graph, assignment: dict[Hashable, str]
) -> list[tuple[Hashable, Hashable]]:
    """The edges between nodes of different hosts, in the same order on every host."""
    edges = []
    for x, y in graph.edges():
        if assignment[x] != assignment[y]:
            x, y = sorted((x, y), key=sort_key)  # noqa: PLW2901
            edges.append((x, y))
    edges.sort(key=lambda e: (sort_key(e[0]), sort_key(e[1])))
    return edges
