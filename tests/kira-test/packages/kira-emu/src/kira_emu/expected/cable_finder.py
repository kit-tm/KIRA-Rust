from __future__ import annotations

from collections.abc import Hashable, Iterator
from typing import TYPE_CHECKING

from kira_emu.expected.cable_connection import CableConnection
from kira_emu.expected.connection_finder import ConnectionFinder, NodeLookup

if TYPE_CHECKING:
    from ns_emu.network import Network


class CableFinder(ConnectionFinder):
    """The cables between two nodes, local or on other hosts of a cluster."""

    def find(
        self, network: Network, node: NodeLookup
    ) -> Iterator[tuple[Hashable, Hashable, CableConnection]]:
        for (x, y, _), cable in network.cables.items():
            if x not in network.switches and y not in network.switches:
                yield x, y, CableConnection(node(x), node(y), cable)
