from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu import netns
from ns_emu.network.setup.setup_step import SetupStep

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class CreateNamespaces(SetupStep):
    """Creates and pins the namespaces of all hosts and switches."""

    def run(self, network: Network) -> None:
        netns.create(network.namespaces)
