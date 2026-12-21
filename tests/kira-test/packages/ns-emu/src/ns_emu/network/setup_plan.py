from __future__ import annotations

from ns_emu.netns import Namespace, Veth


class SetupPlan:
    """What the setup steps create in batches: the bridges, the veth pairs, the
    interfaces to bring up and the bridge ports to attach.
    """

    def __init__(self) -> None:
        # namespace of a switch -> options of `ip link add br0 type bridge`
        self.bridges: dict[Namespace, list[str]] = {}
        self.veths: list[Veth] = []
        self.interfaces: dict[Namespace, list[str]] = {}
        self.bridge_ports: dict[Namespace, list[str]] = {}

    def add_interface(self, ns: Namespace, ifname: str) -> None:
        self.interfaces.setdefault(ns, []).append(ifname)

    def add_veth(self, veth: Veth) -> None:
        self.veths.append(veth)
        for ns, ifname in veth.ends():
            self.add_interface(ns, ifname)

    def add_bridge_port(self, ns: Namespace, ifname: str) -> None:
        self.bridge_ports.setdefault(ns, []).append(ifname)
