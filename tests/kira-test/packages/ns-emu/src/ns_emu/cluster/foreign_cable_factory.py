from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.cluster.foreign_cable import ForeignCable
from ns_emu.network.factories import CableFactory

if TYPE_CHECKING:
    from ns_emu.cluster.cluster import Cluster
    from ns_emu.network import Network
    from ns_emu.topology import Edge


class ForeignCableFactory(CableFactory):
    """The cable between two hosts emulated on other hosts of the cluster, to know
    the whole topology here.
    """

    def __init__(self, cluster: Cluster) -> None:
        self.cluster = cluster

    def accepts(self, network: Network, edge: Edge) -> bool:
        return not any(network.is_local(end) for end in edge.ends())

    def create(self, network: Network, edge: Edge) -> ForeignCable:
        _ = network
        return ForeignCable(self.cluster.host_of(edge.x), self.cluster.host_of(edge.y))
