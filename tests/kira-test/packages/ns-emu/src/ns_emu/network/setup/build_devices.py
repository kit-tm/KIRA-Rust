from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.network.setup.setup_step import SetupStep

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class BuildDevices(SetupStep):
    """Creates the device of every node by the builder of its kind."""

    def run(self, network: Network) -> None:
        for tid in network.topology.graph:
            network.builder_for(tid).build(network, tid)
