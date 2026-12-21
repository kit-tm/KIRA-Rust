from __future__ import annotations

import logging
from typing import TYPE_CHECKING

from ns_emu import netns
from ns_emu.network.setup.setup_step import SetupStep

if TYPE_CHECKING:
    from ns_emu.network.network import Network

logger = logging.getLogger(__name__)


class WaitIpv6Ready(SetupStep):
    """Waits until IPv6 is configured on the interfaces of the hosts, as on a booted
    host: daemons joining multicast groups at their start fail before that.
    """

    def __init__(self, timeout: float = 10.0) -> None:
        self.timeout = timeout

    def run(self, network: Network) -> None:
        interfaces = {
            ns: network.plan.interfaces.get(ns, []) for ns in network.hosts.values()
        }
        not_ready = netns.wait_ipv6_ready(interfaces, self.timeout)
        if not_ready:
            logger.warning(
                f"IPv6 not configured on {len(not_ready)} interfaces:"
                f" {', '.join(not_ready[:10])}"
            )
