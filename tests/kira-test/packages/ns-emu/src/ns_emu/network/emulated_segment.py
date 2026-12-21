from __future__ import annotations

from collections.abc import Hashable
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ns_emu.network.switch import Switch
    from ns_emu.network.switch_port import SwitchPort
    from ns_emu.network.trunk import Trunk
    from ns_emu.topology import Port, Segment


class EmulatedSegment:
    """The switches, ports and trunks of a segment, and the frames it drops between
    two of its ports (`block`), as a partial failure of the medium: an ACL, port
    isolation, two radios out of each other's range.
    """

    def __init__(self, segment: Segment) -> None:
        self.segment = segment
        self.switches: dict[Hashable, Switch] = {}
        self.ports: dict[Port, SwitchPort] = {}
        self.trunks: dict[frozenset, Trunk] = {}
        # (sender, receiver): the frames from sender out of receiver's port are dropped
        self._blocked: set[tuple[Port, Port]] = set()

    def connected(self, a: Port, b: Port) -> bool:
        """Whether frames pass between port a and port b (ignoring blocks)."""
        if not (self.ports[a].is_up() and self.ports[b].is_up()):
            return False
        path = self.segment.switch_path(a, b)
        if not all(self.switches[s].is_up() for s in path):
            return False
        return all(
            self.trunks[frozenset(hop)].is_up()
            for hop in zip(path, path[1:], strict=False)
        )

    def block(self, sender: Port, receiver: Port, blocked: bool = True) -> None:
        """Drops (or forwards again) the frames from sender's port to receiver's."""
        if ((sender, receiver) in self._blocked) == blocked:
            return
        to_port, from_port = self.ports[receiver], self.ports[sender]
        to_port.switch.block(to_port.bridge_ifname, from_port.mac, blocked)
        if blocked:
            self._blocked.add((sender, receiver))
        else:
            self._blocked.discard((sender, receiver))

    def is_blocked(self, sender: Port, receiver: Port) -> bool:
        return (sender, receiver) in self._blocked
