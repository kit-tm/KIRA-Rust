from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.topology.errors import TopologyError
from ns_emu.topology.topology_rule import TopologyRule

if TYPE_CHECKING:
    from ns_emu.topology.physical_topology import PhysicalTopology


class NoSelfLinks(TopologyRule):
    """A cable connects two different nodes."""

    def check(self, topology: PhysicalTopology) -> None:
        for edge in topology.edges():
            if edge.x == edge.y:
                raise TopologyError(f"node {edge.x} has a link to itself")
