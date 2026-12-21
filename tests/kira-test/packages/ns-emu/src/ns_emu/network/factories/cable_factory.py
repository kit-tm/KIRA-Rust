from __future__ import annotations

from abc import ABC, abstractmethod
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ns_emu.network.cable import Cable
    from ns_emu.network.network import Network
    from ns_emu.topology import Edge


class CableFactory(ABC):
    """Creates the cables of one kind of edge, e.g. between two hosts.

    The network asks its factories in order and takes the first that accepts an edge.
    """

    @abstractmethod
    def accepts(self, network: Network, edge: Edge) -> bool: ...

    @abstractmethod
    def create(self, network: Network, edge: Edge) -> Cable:
        """The cable of the edge, its batched setup added to the network's plan."""
