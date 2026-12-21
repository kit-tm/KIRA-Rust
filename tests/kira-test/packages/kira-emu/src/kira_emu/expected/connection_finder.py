from __future__ import annotations

from abc import ABC, abstractmethod
from collections.abc import Callable, Hashable, Iterator
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ns_emu.network import Network

    from kira_emu.emulation.node import KIRANode
    from kira_emu.expected.connection import Connection

# the kirad node of a topology id, None if emulated on another host
NodeLookup = Callable[[Hashable], "KIRANode | None"]


class ConnectionFinder(ABC):
    """Finds the connections of one kind between kirad nodes in a network.

    The logical view asks all of its finders, so a new kind of connection is a new
    finder, not a change of the view.
    """

    @abstractmethod
    def find(
        self, network: Network, node: NodeLookup
    ) -> Iterator[tuple[Hashable, Hashable, Connection]]:
        """The connections with the topology ids of their ends."""
