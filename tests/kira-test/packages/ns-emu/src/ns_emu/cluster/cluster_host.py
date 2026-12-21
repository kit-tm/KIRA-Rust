from dataclasses import dataclass
from ipaddress import IPv4Address, IPv6Address


@dataclass(frozen=True)
class ClusterHost:
    name: str
    address: IPv4Address | IPv6Address
    nodes: tuple[str, ...] = ()
