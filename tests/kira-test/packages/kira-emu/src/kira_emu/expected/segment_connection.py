from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.network import EmulatedSegment

from kira_emu.domain.segments import SegmentPath
from kira_emu.expected.connection import Connection

if TYPE_CHECKING:
    from kira_emu.emulation.node import KIRANode


class SegmentConnection(Connection):
    """The way between the ports of two members of a segment.

    `down()` drops only the frames between the two ports (by nftables in the
    bridges), as if the members couldn't hear each other while both keep their
    carrier for the other members. It is always silent (`silent` is ignored).
    `block(source)` drops only the frames of one member to the other, a
    unidirectional connection.
    """

    def __init__(self, segment: EmulatedSegment, path: SegmentPath) -> None:
        self.segment = segment
        self.path = path
        self._ports = tuple(segment.ports[p] for p in path.ports)

    def __str__(self) -> str:
        a, b = self._ports
        return f"{a.node}/{a.node_ifname} - {b.node}/{b.node_ifname}"

    @property
    def nodes(self) -> tuple[KIRANode, KIRANode]:
        return self._ports[0].node, self._ports[1].node

    def _direction(self, source: KIRANode) -> tuple:
        sender, receiver = self.path.ports
        if self._ports[0].node != source:
            sender, receiver = receiver, sender
        return sender, receiver

    def block(self, source: KIRANode) -> None:
        """Drops the frames from the member `source` to the other one."""
        self.segment.block(*self._direction(source))

    def unblock(self, source: KIRANode) -> None:
        self.segment.block(*self._direction(source), blocked=False)

    def blocked(self) -> set[KIRANode]:
        """The members whose frames to the other member are dropped."""
        return {
            node
            for node in self.nodes
            if self.segment.is_blocked(*self._direction(node))
        }

    def down(self, silent: bool = True) -> None:
        _ = silent
        for node in self.nodes:
            self.block(node)

    def up(self) -> None:
        for node in self.nodes:
            self.unblock(node)

    def is_up(self) -> bool:
        return not self.blocked() and self.segment.connected(*self.path.ports)

    def hung(self) -> bool:
        return bool(self.blocked())

    def is_local(self) -> bool:
        return True

    def fails_silently(self) -> bool:
        return True

    def id(self, of: KIRANode) -> str | None:
        for port in self._ports:
            if port.node == of:
                return port.node_ifname
        return None
