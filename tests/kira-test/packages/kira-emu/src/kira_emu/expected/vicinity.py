from __future__ import annotations

from collections.abc import Callable, Hashable, Iterator
from typing import TYPE_CHECKING, Any

import networkx as nx
from kira_common.domain import VICINITY_RADIUS, NodeID

if TYPE_CHECKING:
    from kira_emu.node import KIRANode


class Vicinity[T: Hashable]:
    """The vicinity of a node as kirad should know it, in a graph of the links up, and
    how it compares to what the node's kirad reports.

    `tid_of` maps the NodeIDs kirad reports to topology ids.
    """

    def __init__(self, tid: T, up: nx.Graph, tid_of: Callable[[NodeID], T]) -> None:
        self.tid = tid
        self.up = up
        self.tid_of = tid_of

    def hop_counts(self) -> dict[T, int]:
        hop_counts: dict[Any, int] = nx.single_source_shortest_path_length(
            self.up, self.tid, cutoff=VICINITY_RADIUS
        )
        return {v: hc for v, hc in hop_counts.items() if v != self.tid}

    def nodes(self) -> Iterator[T]:
        return iter(self.hop_counts())

    def edges(self) -> Iterator[tuple[T, T]]:
        """The edges between nodes of the vicinity and the root, except those
        between two nodes at its edge.
        """
        hop_counts: dict[T, int] = {**self.hop_counts(), self.tid: 0}
        for u, v in self.up.edges():
            uhc, vhc = hop_counts.get(u), hop_counts.get(v)
            if uhc is None or vhc is None:
                continue
            if uhc == VICINITY_RADIUS and vhc == VICINITY_RADIUS:
                continue
            yield u, v

    def paths(self) -> Iterator[list[T]]:
        """All paths of at most the vicinity radius to the nodes of the vicinity,
        without the root.
        """
        for v in self.nodes():
            for path in nx.shortest_simple_paths(self.up, self.tid, v):
                path_to_v = path[1:]
                if len(path_to_v) > VICINITY_RADIUS:
                    break  # the paths come by length
                yield path_to_v

    def known_nodes(self, of: KIRANode) -> Iterator[T]:
        return map(self.tid_of, of.reported.vicinity() or [])

    def known_edges(self, of: KIRANode) -> Iterator[tuple[T, T]]:
        return (
            (self.tid_of(x), self.tid_of(y))
            for x, y in of.reported.vicinity_edges() or []
        )

    def unknown_nodes(self, of: KIRANode) -> Iterator[T]:
        """The nodes of the vicinity the node's kirad doesn't know."""
        known = set(self.known_nodes(of))
        return (v for v in self.nodes() if v not in known)

    def unknown_edges(self, of: KIRANode) -> Iterator[tuple[T, T]]:
        known = set(self.known_edges(of))
        return ((x, y) for x, y in self.edges() if {(x, y), (y, x)}.isdisjoint(known))

    def additional_nodes(self, of: KIRANode) -> Iterator[T]:
        """The nodes the node's kirad knows that aren't in its vicinity."""
        expected = set(self.nodes())
        return (v for v in self.known_nodes(of) if v not in expected)
