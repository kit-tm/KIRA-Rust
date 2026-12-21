from __future__ import annotations

import logging
import os
from functools import cached_property
from ipaddress import IPv4Network
from typing import TYPE_CHECKING

from ns_emu import netns
from ns_emu.netns import Namespace, Veth

if TYPE_CHECKING:
    from kira_emu.node import KIRANode

logger = logging.getLogger(__name__)

OTEL_BRIDGE = "otelbr"
OTLP_ENDPOINTS = ("OTEL_EXPORTER_OTLP_ENDPOINT", "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")


class OtelCollector:
    """The connection of the nodes to the OpenTelemetry collector of the host: a
    bridge in a namespace of its own, joined to the host by a veth and to every node
    with OpenTelemetry by an interface in `network` (IPv4, apart from KIRA).
    """

    def __init__(self, prefix: str, network: IPv4Network) -> None:
        self.prefix = prefix
        self.network = network
        hosts = network.hosts()
        self.host_ip = next(hosts)
        self._node_ips = hosts

    @cached_property
    def switch(self) -> Namespace:
        """The namespace of the bridge, created on the first node connected."""
        logger.info("Initializing Otel Node ...")
        if all(
            env not in os.environ
            for env in (
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            )
        ):
            logger.warning(
                "You haven't set any OTEL_EXPORTER_OTLP*_ENDPOINT environment variable."
                " OpenTelemetry probably won't work."
            )

        switch = Namespace(f"{self.prefix}-otel")
        netns.create([switch])
        switch.ip("link", "add", OTEL_BRIDGE, "type", "bridge")
        switch.ip("link", "set", "dev", OTEL_BRIDGE, "up")
        switch.ip("link", "set", "dev", "lo", "up")

        # the host end stays in the namespace of this process for the connection
        host_if = f"otel-{self.prefix.removeprefix('kira-')}"[: netns.MAX_IFNAME_LEN]
        netns.ip_batch(
            [
                f"link add {host_if} type veth peer name otels netns {switch.id}",
                f"address add {self.host_ip.exploded}/{self.network.prefixlen}"
                f" dev {host_if}",
                f"link set dev {host_if} up",
            ]
        )
        switch.ip("link", "set", "dev", "otels", "master", OTEL_BRIDGE)
        switch.ip("link", "set", "dev", "otels", "up")
        return switch

    def connect(self, node: KIRANode, index: int) -> None:
        """Connects the node, whose interface names get the number `index`, before
        its kirad starts.
        """
        if node.is_up():
            raise NotImplementedError(
                "OpenTelemetry must be enabled before kirad is started"
            )
        ip = next(self._node_ips, None)
        if ip is None:
            raise RuntimeError(
                f"Run out of IPs in {self.network} to assign to OTel interfaces"
            )

        # name in the node and in the switch, unique in both
        if_node, if_switch = f"otel{index}", f"oteln{index}"
        netns.connect([Veth(node, if_node, self.switch, if_switch)])
        self.switch.ip("link", "set", "dev", if_switch, "master", OTEL_BRIDGE)
        self.switch.ip("link", "set", "dev", if_switch, "up")

        # no automatic IPv6 address: don't gain KIRA connectivity via the switch
        node.ip("link", "set", "dev", if_node, "addrgenmode", "none")
        node.ip("link", "set", "dev", if_node, "up")
        node.ip(
            "address", "add", f"{ip.exploded}/{self.network.prefixlen}", "dev", if_node
        )
        node.ip("route", "add", "default", "dev", if_node)

    def close(self) -> None:
        """Deletes the namespace of the bridge, if created, with the host's end of
        its veth.
        """
        if "switch" in self.__dict__:
            netns.delete([self.switch])
            del self.__dict__["switch"]
