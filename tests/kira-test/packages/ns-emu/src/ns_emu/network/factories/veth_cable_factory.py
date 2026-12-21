from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.netns import Veth
from ns_emu.network.factories.cable_factory import CableFactory
from ns_emu.network.veth_cable import VethCable

if TYPE_CHECKING:
    from ns_emu.network.network import Network
    from ns_emu.topology import Edge


class VethCableFactory(CableFactory):
    """A veth pair between two hosts emulated here."""

    def accepts(self, network: Network, edge: Edge) -> bool:
        return all(network.is_local_host(end) for end in edge.ends())

    def create(self, network: Network, edge: Edge) -> VethCable:
        x, y = edge.ends()
        if_x, if_y = network.names.host_pair(
            x, y, network.host_index(x), network.host_index(y), edge.key
        )
        veth = Veth(network.hosts[x], if_x, network.hosts[y], if_y)
        network.plan.add_veth(veth)
        return VethCable(veth)
