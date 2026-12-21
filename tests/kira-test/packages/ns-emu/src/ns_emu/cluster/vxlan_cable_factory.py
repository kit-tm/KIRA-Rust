from __future__ import annotations

from collections.abc import Hashable
from typing import TYPE_CHECKING

from ns_emu.cluster.vxlan_cable import VxlanCable
from ns_emu.network.factories import CableFactory

if TYPE_CHECKING:
    from ns_emu.cluster.cluster import Cluster
    from ns_emu.cluster.cross_link import CrossLink
    from ns_emu.network import Network
    from ns_emu.topology import Edge


class VxlanCableFactory(CableFactory):
    """The cable of a host emulated here to a host on another host of the cluster."""

    def __init__(self, cluster: Cluster) -> None:
        self.cluster = cluster
        self._links: dict[frozenset[Hashable], CrossLink] | None = None

    def accepts(self, network: Network, edge: Edge) -> bool:
        x, y = edge.ends()
        return (x in network.hosts and not network.is_local(y)) or (
            y in network.hosts and not network.is_local(x)
        )

    def create(self, network: Network, edge: Edge) -> VxlanCable:
        if self._links is None:
            self._links = {
                frozenset((link.local_tid, link.remote_tid)): link
                for link in self.cluster.cross_links(network.topology.graph)
            }
        link = self._links[frozenset(edge.ends())]
        return VxlanCable(network.hosts[link.local_tid], link)
