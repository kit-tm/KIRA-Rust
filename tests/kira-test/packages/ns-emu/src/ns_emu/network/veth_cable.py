from __future__ import annotations

from ns_emu.netns import Namespace, Veth
from ns_emu.network.cable import Cable
from ns_emu.network.ingress_drop import drop_ingress


class VethCable(Cable):
    """A cable emulated by a veth pair, from one namespace to another."""

    def __init__(self, veth: Veth) -> None:
        self.veth = veth

    def __str__(self) -> str:
        v = self.veth
        return f"{v.ns_x.id}/{v.if_x} - {v.ns_y.id}/{v.if_y}"

    def _set_carrier(self, up: bool) -> None:
        self.veth.set_up(up)

    def _set_dropping(self, drop: bool) -> None:
        for ns, ifname in self.veth.ends():
            drop_ingress(ns, ifname, drop)

    def interface(self, of: Namespace) -> str | None:
        for ns, ifname in self.veth.ends():
            if ns == of:
                return ifname
        return None
