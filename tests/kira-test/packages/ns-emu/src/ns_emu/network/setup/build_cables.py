from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.network.setup.setup_step import SetupStep
from ns_emu.topology import TopologyError

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class BuildCables(SetupStep):
    """Creates the cable of every edge by the first factory that accepts it.

    Edges with an end emulated on another host and no factory are left to the
    cluster setup.
    """

    def run(self, network: Network) -> None:
        for edge in network.topology.edges():
            factory = network.factory_for(edge)
            if factory is not None:
                # hosts before switches, so a port is listed from its host
                x, y = sorted(edge.ends(), key=network.topology.is_switch)
                network.cables[x, y, edge.key] = factory.create(network, edge)
            elif all(network.is_local(end) for end in edge.ends()):
                raise TopologyError(f"no kind of cable for {edge}")
