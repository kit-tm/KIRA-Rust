from __future__ import annotations

from collections.abc import Hashable
from dataclasses import dataclass, field

import networkx as nx

from ns_emu.topology.edge import Edge
from ns_emu.topology.port import Port


@dataclass
class Segment[T: Hashable]:
    """One L2 broadcast domain: switches joined by trunks, and the ports of the nodes
    at them. Named after its first switch.
    """

    name: str
    switches: list[T]
    trunks: list[Edge[T]]
    ports: list[Port[T]] = field(default_factory=list)

    @property
    def members(self) -> list[T]:
        """The nodes with ports in the segment, each once."""
        return list(dict.fromkeys(port.node for port in self.ports))

    def ports_of(self, node: T) -> list[Port[T]]:
        return [port for port in self.ports if port.node == node]

    def switch_path(self, a: Port[T], b: Port[T]) -> list[T]:
        """The switches a frame from port a to port b passes, in order."""
        graph = nx.Graph()
        graph.add_nodes_from(self.switches)
        graph.add_edges_from(trunk.ends() for trunk in self.trunks)
        return nx.shortest_path(graph, a.switch, b.switch)
