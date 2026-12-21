from __future__ import annotations

from ns_emu.cluster.cross_link import CrossLink
from ns_emu.cluster.vnis import vxlan_ifname
from ns_emu.netns import Namespace
from ns_emu.network.cable import Cable


class VxlanCable(Cable):
    """A cable to a host emulated on another host: a VXLAN interface of the local host
    (created by the `CreateVxlans` step).

    Only the local end is set down or up. The other host keeps its end up, but no
    packet passes in either direction while the local end is down; the other host
    doesn't learn about the change. It can't hang: that needs both ends.
    """

    def __init__(self, ns: Namespace, link: CrossLink) -> None:
        self.ns = ns
        self.link = link
        self.ifname = vxlan_ifname(link.vni)

    @property
    def remote_host(self) -> str:
        return self.link.remote_host.name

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
