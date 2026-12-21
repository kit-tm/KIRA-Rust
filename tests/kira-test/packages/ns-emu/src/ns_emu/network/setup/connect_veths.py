from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu import netns
from ns_emu.network.setup.setup_step import SetupStep

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class ConnectVeths(SetupStep):
    """Creates all veth pairs at once, with each end in its namespace and still down."""

    def run(self, network: Network) -> None:
        netns.connect(network.plan.veths)
