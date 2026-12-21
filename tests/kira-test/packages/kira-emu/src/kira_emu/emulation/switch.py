"""The links of the topology as kirad sees it over switched segments.

The topology as kirad sees it (see `kira_emu.domain.segments`) has a `SegmentLink`
between every two ports of different members of a segment, and a `LinkBundle` between
nodes connected more than once. The switches, ports and trunks themselves are
`ns_emu.network` cables.

`SegmentLink.down()` drops only the frames between two ports (by nftables in the
bridges), as if the two members couldn't hear each other while both keep their
carrier. This is the failure of one edge of the topology kirad sees, so tests that
fail links of the topology work on segments too. It is always silent (`silent` is
ignored): the members keep the carrier for the others. `block(source)` drops only the
frames of one member to the other, a unidirectional link.
"""

from __future__ import annotations

from ns_emu.network import EmulatedSegment

from kira_emu.domain.segments import SegmentPath
from kira_emu.emulation.link import KIRALink
from kira_emu.emulation.node import KIRANode


class SegmentLink(KIRALink):
    """The way between the ports of two members of a segment (see the module)."""

    def __init__(self, segment: EmulatedSegment, path: SegmentPath) -> None:
        self.segment = segment
        self.path = path
        self._ports = tuple(segment.ports[p] for p in path.ports)
        self._nodes = (self._ports[0].node, self._ports[1].node)

    def __str__(self) -> str:
        a, b = self._ports
        return f"{a.node}/{a.node_ifname} - {b.node}/{b.node_ifname}"

    @property
    def nodes(self) -> tuple[KIRANode, KIRANode]:
        return self._nodes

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
            for node in self._nodes
            if self.segment.is_blocked(*self._direction(node))
        }

    def down(self, silent: bool = True) -> None:
        for node in self._nodes:
            self.block(node)

    def up(self) -> None:
        for node in self._nodes:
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


class LinkBundle(KIRALink):
    """Several links between two nodes, up while one of them is up.

    `down()` and `up()` act on all of them, `down(silent=True)` fails them silently
    (see KIRALink).
    """

    def __init__(self, links: list[KIRALink]) -> None:
        self.links = links

    def __str__(self) -> str:
        return f"bundle of {len(self.links)} links"

    def down(self, silent: bool = False) -> None:
        for link in self.links:
            link.down(silent)

    def up(self) -> None:
        for link in self.links:
            link.up()

    def is_up(self) -> bool:
        return any(link.is_up() for link in self.links)

    def is_local(self) -> bool:
        return all(link.is_local() for link in self.links)

    def fails_silently(self) -> bool:
        return any(link.fails_silently() for link in self.links)

    def hung(self) -> bool:
        return not self.is_up() and all(link.hung() for link in self.links)

    def id(self, of: KIRANode) -> str | None:
        """The interface of the first link up, of the first one if none is up."""
        ups = [link for link in self.links if link.is_up()] or self.links
        return ups[0].id(of)
