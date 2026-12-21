"""Finding the segments of a topology: its switches joined by trunks."""

from __future__ import annotations

from typing import TYPE_CHECKING

import networkx as nx

from ns_emu.topology.port import Port
from ns_emu.topology.segment import Segment

if TYPE_CHECKING:
    from ns_emu.topology.physical_topology import PhysicalTopology


def find_segments(topology: PhysicalTopology) -> list[Segment]:
    """The segments with their trunks and ports, in the same order on every run.

    Sorted by the string of the node IDs, which may mix types (GML labels are
    strings, ids integers).
    """
    switches = set(topology.switches())
    trunk_graph = topology.graph.subgraph(switches)
    components = sorted(
        (sorted(c, key=str) for c in nx.connected_components(trunk_graph)),
        key=lambda c: str(c[0]),
    )
    segments = []
    for component in components:
        members = set(component)
        segment = Segment(
            name=str(component[0]),
            switches=component,
            trunks=[
                e
                for e in topology.edges(component)
                if e.x in members and e.y in members
            ],
        )
        for switch in component:
            segment.ports += [
                Port(edge.other(switch), switch, edge.key)
                for edge in topology.edges(switch)
                if edge.other(switch) not in switches
            ]
        segments.append(segment)
    return segments
