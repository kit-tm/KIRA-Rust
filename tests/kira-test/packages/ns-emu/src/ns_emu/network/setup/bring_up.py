from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu import netns
from ns_emu.network.setup.setup_step import SetupStep

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class BringUp(SetupStep):
    """Sets the loopback and all interfaces of every namespace up."""

    def run(self, network: Network) -> None:
        netns.bring_up(
            {ns: network.plan.interfaces.get(ns, []) for ns in network.namespaces}
        )
