from __future__ import annotations

import json
from functools import cached_property
from typing import TYPE_CHECKING

from ns_emu.netns import Namespace, Veth
from ns_emu.network.veth_cable import VethCable

if TYPE_CHECKING:
    from ns_emu.network.switch import Switch
    from ns_emu.topology import Port


class SwitchPort(VethCable):
    """The cable of a host to a switch: a veth pair from the host to the bridge.

    Pulling it is seen only by that host; the other members of the segment notice the
    loss by the missing frames.
    """

    def __init__(self, port: Port, node: Namespace, switch: Switch, veth: Veth) -> None:
        super().__init__(veth)
        self.port = port
        self.node = node
        self.switch = switch

    def __str__(self) -> str:
        return f"port {self.node_ifname} of {self.node} at {self.switch}"

    @property
    def node_ifname(self) -> str:
        return self.veth.if_x

    @property
    def bridge_ifname(self) -> str:
        return self.veth.if_y

    @cached_property
    def mac(self) -> str:
        """The MAC address of the host's interface."""
        out = self.node.ip("-j", "link", "show", "dev", self.node_ifname).stdout
        return json.loads(out)[0]["address"]

    def _carrier_allowed(self) -> bool:
        # a switch without power keeps the cable dark
        return self.switch.powered()
