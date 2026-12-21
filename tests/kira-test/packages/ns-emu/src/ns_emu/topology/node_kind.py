from __future__ import annotations

from abc import ABC, abstractmethod
from collections.abc import Hashable, Mapping
from typing import Any


class NodeKind(ABC):
    """What a node of the topology is (a host, a switch, ...), told by its attributes.

    `PhysicalTopology` asks its kinds in order and takes the first that matches.
    """

    name: str

    @abstractmethod
    def matches(self, attributes: Mapping[str, Any]) -> bool: ...

    def check(self, tid: Hashable, attributes: Mapping[str, Any]) -> None:
        """Raises TopologyError if a node of this kind can't have these attributes."""
        _ = tid, attributes
