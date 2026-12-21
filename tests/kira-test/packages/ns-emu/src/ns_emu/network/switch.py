from __future__ import annotations

import json
from collections.abc import Hashable
from typing import TYPE_CHECKING

from ns_emu.netns import Namespace
from ns_emu.network.bridge_filter import BridgeFilter

if TYPE_CHECKING:
    from ns_emu.network.switch_port import SwitchPort
    from ns_emu.network.trunk import Trunk
    from ns_emu.topology import Port

BRIDGE = "br0"


class Switch:
    """An L2 switch: a Linux bridge `br0` in a namespace of its own.

    `down()` cuts the power: the bridge stops and its ports and trunks lose the
    carrier. `down(carrier=False)` lets it hang: the bridge stops, the carrier stays.
    """

    def __init__(self, tid: Hashable, ns: Namespace) -> None:
        self.tid = tid
        self.ns = ns
        self.ports: dict[Port, SwitchPort] = {}
        self.trunks: list[Trunk] = []
        self.filter = BridgeFilter(ns)
        self._is_up = True
        self._powered = True

    def __str__(self) -> str:
        return f"switch {self.tid}"

    def down(self, carrier: bool = True) -> None:
        """Stops forwarding. With `carrier`, all ports lose the carrier as well."""
        self.ns.ip("link", "set", "dev", BRIDGE, "down")
        if carrier:
            for cable in self._cables():
                cable.veth.set_up(False)
        self._is_up = False
        self._powered = not carrier

    def hang(self) -> None:
        self.down(carrier=False)

    def up(self) -> None:
        """Forwards again, and brings back the carrier of the ports and trunks the
        switch took down (not of those taken down on their own).
        """
        if not self._powered:
            for cable in self._cables():
                if cable.wants_carrier():
                    cable.veth.set_up(True)
        self.ns.ip("link", "set", "dev", BRIDGE, "up")
        self._is_up = True
        self._powered = True

    def _cables(self) -> list[SwitchPort | Trunk]:
        return [*self.ports.values(), *self.trunks]

    def is_up(self) -> bool:
        return self._is_up

    def powered(self) -> bool:
        """Whether the ports have carrier (unless taken down on their own)."""
        return self._powered

    def set_options(self, *options: str) -> None:
        """Changes options of the bridge, e.g. `mcast_querier 0`."""
        self.ns.ip("link", "set", "dev", BRIDGE, "type", "bridge", *options)

    def mdb(self) -> list[dict]:
        """The multicast groups the bridge learned by MLD snooping (`bridge mdb`)."""
        out = self.ns.run("bridge", "-j", "mdb", "show", "dev", BRIDGE).stdout
        entries = []
        for item in json.loads(out or "[]"):
            entries.extend(item.get("mdb", []))
        return entries

    def forget(self, port_ifname: str, group: str) -> None:
        """Removes the membership of the port in the multicast group the bridge
        learned (`bridge mdb del`), as if it had timed out.
        """
        self.ns.run(
            "bridge", "mdb", "del", "dev", BRIDGE, "port", port_ifname, "grp", group
        )

    def block(self, port_ifname: str, source_mac: str, blocked: bool) -> None:
        """Drops (or forwards again) the frames from `source_mac` out of the port."""
        self.filter.block(port_ifname, source_mac, blocked)
