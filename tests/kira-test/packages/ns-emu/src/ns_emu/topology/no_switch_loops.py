from __future__ import annotations

from typing import TYPE_CHECKING

import networkx as nx

from ns_emu.topology.errors import TopologyError
from ns_emu.topology.topology_rule import TopologyRule

if TYPE_CHECKING:
    from ns_emu.topology.physical_topology import PhysicalTopology


class NoSwitchLoops(TopologyRule):
    """The trunks form no loop (parallel trunks included): redundant L2 paths need
    STP, which the bridges don't run.
    """

    def check(self, topology: PhysicalTopology) -> None:
        trunks = topology.graph.subgraph(topology.switches())
        if trunks.number_of_nodes() and not nx.is_forest(trunks):
            cycle = nx.find_cycle(trunks)
            raise TopologyError(
                f"switches form a loop {cycle}: redundant L2 paths need STP,"
                " which the emulation doesn't support"
            )
