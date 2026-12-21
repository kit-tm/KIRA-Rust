from __future__ import annotations

from ns_emu.netns import Namespace
from ns_emu.network.cable import Cable


class VxlanCable(Cable):
    """A cable to a host emulated on another host: a VXLAN interface of the local host.

    Only the local end is set down or up. The other host keeps its end up, but no
    packet passes in either direction while the local end is down; the other host
    doesn't learn about the change. It can't hang: that needs both ends.
    """

    def __init__(self, ns: Namespace, ifname: str, remote_host: str) -> None:
        self.ns = ns
        self.ifname = ifname
        self.remote_host = remote_host

    def __str__(self) -> str:
        return f"{self.ns.id}/{self.ifname} - host {self.remote_host}"

    def _set_carrier(self, up: bool) -> None:
        self.ns.ip("link", "set", "dev", self.ifname, "up" if up else "down")

    def _set_dropping(self, drop: bool) -> None:
        raise NotImplementedError("VXLAN cables fail only with the carrier")

    def interface(self, of: Namespace) -> str | None:
        return self.ifname if of == self.ns else None

    def is_local(self) -> bool:
        return False
