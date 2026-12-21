from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.netns import Veth
from ns_emu.network.veth_cable import VethCable

if TYPE_CHECKING:
    from ns_emu.network.switch import Switch


class Trunk(VethCable):
    """The cable between two switches: a veth pair between their bridges."""

    def __init__(self, x: Switch, y: Switch, veth: Veth) -> None:
        super().__init__(veth)
        self.switches = (x, y)

    def __str__(self) -> str:
        x, y = self.switches
        return f"trunk {x.tid} - {y.tid}"

    def _carrier_allowed(self) -> bool:
        return all(switch.powered() for switch in self.switches)
