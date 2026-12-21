from __future__ import annotations

from collections.abc import Hashable, Iterator
from typing import TYPE_CHECKING

from kira_emu.domain.segments import segment_paths
from kira_emu.expected.connection_finder import ConnectionFinder, NodeLookup
from kira_emu.expected.segment_connection import SegmentConnection

if TYPE_CHECKING:
    from ns_emu.network import Network


class SegmentFinder(ConnectionFinder):
    """The paths through a segment between ports of two of its members."""

    def find(
        self, network: Network, node: NodeLookup
    ) -> Iterator[tuple[Hashable, Hashable, SegmentConnection]]:
        _ = node
        for emulated in network.segments.values():
            for path in segment_paths(emulated.segment):
                a, b = path.ports
                yield a.node, b.node, SegmentConnection(emulated, path)
