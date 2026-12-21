from __future__ import annotations

import contextlib
import os
import re
import socket
from functools import cached_property
from ipaddress import AddressValueError, IPv6Address
from subprocess import TimeoutExpired, run
from typing import TYPE_CHECKING

import dns.exception
import dns.message
import dns.query
import dns.rcode

from kira_emu.clients.dns_update import dns_update
from kira_emu.clients.dns_update_result import DnsUpdateResult

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode

DEFAULT_DNS_ZONE = "kira.internal"


class DnsClient:
    """The names of a node in kira-dns, and name resolution in its namespace."""

    zone = os.environ.get("KIRA_DNS_ZONE", DEFAULT_DNS_ZONE)

    def __init__(self, node: KIRANode) -> None:
        self.node = node

    @cached_property
    def name(self) -> str:
        """The DNS label kira-dns registers for the node (derived from its name)."""
        label = re.sub(r"[^a-z0-9-]", "-", self.node.name.lower()).strip("-")[:63]
        return label or "node"

    @property
    def fqdn(self) -> str:
        """The name other nodes resolve the node with, e.g. `k11.kira.internal`."""
        return f"{self.name}.{self.zone}"

    def resolve(self, name: str, timeout: float = 10.0) -> list[IPv6Address]:
        """Resolves the name in the node's namespace like any application does.

        Uses `getaddrinfo(3)` (via `getent ahosts`), so the result depends on
        the resolver configuration of the namespace (see `/etc/netns/`).
        """
        try:
            res = run(
                ["ip", "netns", "exec", self.node.id, "getent", "ahosts", name],
                capture_output=True,
                text=True,
                timeout=timeout,
                check=False,
            )
        except TimeoutExpired:
            return []
        addrs = []
        for line in res.stdout.splitlines():
            with contextlib.suppress(AddressValueError, IndexError):
                addr = IPv6Address(line.split()[0])
                if addr not in addrs:
                    addrs.append(addr)
        return addrs

    def is_up(self) -> bool:
        """Returns if kira-dns answers the SOA query of its zone at `[::1]:53`."""
        query = dns.message.make_query(self.zone, "SOA")
        # the socket stays in the namespace it was created in
        with self.node.entered():
            sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
        with sock:
            try:
                response = dns.query.udp(query, "::1", timeout=1, sock=sock)
            except (dns.exception.Timeout, OSError):
                return False
        return response.rcode() == dns.rcode.NOERROR

    def _qualify(self, name: str) -> str:
        """The name relative to the DNS zone or ending with it, fully qualified."""
        name = name.rstrip(".")
        if name == self.zone or name.endswith(f".{self.zone}"):
            return name
        return f"{name}.{self.zone}"

    def register(
        self, name: str, lease: int = 3600, timeout: float = 5.0
    ) -> DnsUpdateResult:
        """Registers the NodeIP of the node under the name, e.g. a service name.

        Sends a DNS UPDATE to kira-dns of the node, requesting `lease` seconds. The
        registration lasts for the lease granted in the result, unless registered again.
        The name is relative to the zone or ends with it.
        """
        return dns_update(
            self.node,
            self.zone,
            self._qualify(name),
            self.node.config.ipv6,
            lease=lease,
            timeout=timeout,
        )

    def deregister(self, name: str, timeout: float = 5.0) -> DnsUpdateResult:
        """Removes the registration of the node under the name with a DNS UPDATE."""
        return dns_update(
            self.node, self.zone, self._qualify(name), None, timeout=timeout
        )
