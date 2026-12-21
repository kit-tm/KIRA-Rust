from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.netns import Veth
from ns_emu.network.factories.cable_factory import CableFactory
from ns_emu.network.trunk import Trunk

if TYPE_CHECKING:
    from ns_emu.network.network import Network
    from ns_emu.topology import Edge


class TrunkFactory(CableFactory):
    """The cable between two switches: a veth pair between ports of their bridges."""

    def accepts(self, network: Network, edge: Edge) -> bool:
        return all(end in network.switches for end in edge.ends())

    def create(self, network: Network, edge: Edge) -> Trunk:
        sx, sy = (network.switches[end] for end in edge.ends())
        if_x = network.names.bridge_side(sx.ns, "t")
        if_y = network.names.bridge_side(sy.ns, "t")
        veth = Veth(sx.ns, if_x, sy.ns, if_y)
        network.plan.add_veth(veth)
        network.plan.add_bridge_port(sx.ns, if_x)
        network.plan.add_bridge_port(sy.ns, if_y)
        trunk = Trunk(sx, sy, veth)
        sx.trunks.append(trunk)
        sy.trunks.append(trunk)
        network.segment_of(edge.x).trunks[frozenset(edge.ends())] = trunk
        return trunk
