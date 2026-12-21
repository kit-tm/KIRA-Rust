from __future__ import annotations

import logging
from typing import TYPE_CHECKING

from ns_emu.cluster.vxlan_cable import VxlanCable
from ns_emu.network.setup import SetupStep

if TYPE_CHECKING:
    from ns_emu.cluster.cluster import Cluster
    from ns_emu.network import Network

logger = logging.getLogger(__name__)


class CreateVxlans(SetupStep):
    """Creates the VXLAN interfaces of the cables to other hosts of the cluster."""

    def __init__(self, cluster: Cluster) -> None:
        self.cluster = cluster

    def run(self, network: Network) -> None:
        cables = [c for c in network.cables.values() if isinstance(c, VxlanCable)]
        logger.info(f"Setting up {len(cables)} VXLAN links to other hosts ...")
        for cable in cables:
            self.cluster.create_vxlan(cable.link, cable.ns)
