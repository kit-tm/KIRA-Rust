from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.network.setup.setup_step import SetupStep

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class SetSysctls(SetupStep):
    """Sets sysctls (e.g. `net.ipv6.conf.all.forwarding`) in every host.

    One after the other: parallel writes contend for the RTNL lock (see
    `Namespace.set_sysctls`).
    """

    def __init__(self, values: dict[str, str | int]) -> None:
        self.values = values

    def run(self, network: Network) -> None:
        for ns in network.hosts.values():
            ns.set_sysctls(self.values)
