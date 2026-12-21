from __future__ import annotations

from collections.abc import Callable, Hashable, Iterator, Sequence
from functools import cached_property
from typing import TYPE_CHECKING

import networkx as nx
from kira_common.domain import NodeID

from kira_emu.expected.cable_finder import CableFinder
from kira_emu.expected.connection_finder import ConnectionFinder, NodeLookup
from kira_emu.expected.link import Link
from kira_emu.expected.segment_finder import SegmentFinder
from kira_emu.expected.vicinity import Vicinity

if TYPE_CHECKING:
    from ns_emu.network import Network

    from kira_emu.emulation.node import KIRANode
    from kira_emu.expected.connection import Connection


def default_finders() -> list[ConnectionFinder]:
    return [CableFinder(), SegmentFinder()]


class LogicalView[T: Hashable]:
    """The topology kirad should see, derived from the state of the network.

    Two nodes are neighbors while one of their connections (see the finders) is up.
    `graph` has an edge between every two nodes with a connection, up or not.
    """

    def __init__(
        self,
        graph: nx.Graph,
        network: Network,
        node: NodeLookup,
        tid_of: Callable[[NodeID], T],
        finders: Sequence[ConnectionFinder] | None = None,
    ) -> None:
        self.graph = graph
        self.network = network
        self.node = node
        self.tid_of = tid_of
        self._finders = list(finders if finders is not None else default_finders())

    @cached_property
    def _links(self) -> dict[frozenset[T], Link]:
        connections: dict[frozenset[T], list[Connection]] = {}
        for finder in self._finders:
            for x, y, connection in finder.find(self.network, self.node):
                connections.setdefault(frozenset((x, y)), []).append(connection)
        return {pair: Link(found) for pair, found in connections.items()}

    def link(self, x: T, y: T) -> Link:
        """The link between x and y, KeyError if they have no connection."""
        return self._links[frozenset((x, y))]

    def get(self, x: T, y: T) -> Link | None:
        return self._links.get(frozenset((x, y)))

    def links(self) -> Iterator[tuple[T, T, Link]]:
        for x, y in self.graph.edges():
            yield x, y, self.link(x, y)

    def links_of(self, x: T) -> Iterator[tuple[T, Link]]:
        for y in self.graph.neighbors(x):
            yield y, self.link(x, y)

    def is_up(self, x: T, y: T) -> bool:
        link = self.get(x, y)
        return link is not None and link.is_up()

    def up_graph(self) -> nx.Graph:
        """The graph of the links up now."""
        up = nx.Graph()
        up.add_nodes_from(self.graph)
        up.add_edges_from((x, y) for x, y, link in self.links() if link.is_up())
        return up

    def component_ids(self) -> dict[T, int]:
        """Connected component of each node (also remote ones) over links up."""
        components = nx.connected_components(self.up_graph())
        return {
            tid: comp_id
            for comp_id, component in enumerate(components)
            for tid in component
        }

    def connected_components(self) -> Iterator[tuple[KIRANode, int]]:
        """The component of each node emulated here (see `component_ids`)."""
        for tid, comp_id in self.component_ids().items():
            node = self.node(tid)
            if node is not None:
                yield node, comp_id

    def vicinity(self, of: T) -> Vicinity[T]:
        """The vicinity of the node as kirad should know it now."""
        return Vicinity(of, self.up_graph(), self.tid_of)
