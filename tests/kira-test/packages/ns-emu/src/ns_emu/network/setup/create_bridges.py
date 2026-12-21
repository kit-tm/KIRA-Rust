from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu import netns
from ns_emu.network.setup.setup_step import SetupStep
from ns_emu.network.switch import BRIDGE

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class CreateBridges(SetupStep):
    """Creates the bridge of every switch."""

    def run(self, network: Network) -> None:
        for ns, options in network.plan.bridges.items():
            netns.ip_batch([f"link add {BRIDGE} type bridge {' '.join(options)}"], ns)
