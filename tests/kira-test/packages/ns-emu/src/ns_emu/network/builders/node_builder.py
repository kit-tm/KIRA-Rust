from __future__ import annotations

from abc import ABC, abstractmethod
from collections.abc import Hashable
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class NodeBuilder(ABC):
    """Creates the device of a node of one kind (see `ns_emu.topology.NodeKind`)."""

    kind: str

    @abstractmethod
    def build(self, network: Network, tid: Hashable) -> None:
        """Adds the node's device to the network and its batched setup to the plan."""
