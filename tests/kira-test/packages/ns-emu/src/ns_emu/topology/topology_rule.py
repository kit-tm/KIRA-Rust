from __future__ import annotations

from abc import ABC, abstractmethod
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ns_emu.topology.physical_topology import PhysicalTopology


class TopologyRule(ABC):
    """A constraint the whole topology has to meet to be emulated."""

    @abstractmethod
    def check(self, topology: PhysicalTopology) -> None:
        """Raises TopologyError if the topology breaks the rule."""
