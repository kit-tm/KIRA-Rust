from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu import netns
from ns_emu.network.setup.setup_step import SetupStep
from ns_emu.network.switch import BRIDGE

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class AttachPorts(SetupStep):
    """Attaches the ports and trunks to their bridges.

    The ports don't take part in IPv6, unlike the bridge, which sends the MLD queries
    as querier.
    """

    def run(self, network: Network) -> None:
        for ns, ports in network.plan.bridge_ports.items():
            netns.ip_batch(
                (
                    f"link set dev {port} addrgenmode none master {BRIDGE}"
                    for port in ports
                ),
                ns,
            )
