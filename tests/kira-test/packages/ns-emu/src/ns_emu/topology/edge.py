from __future__ import annotations

from collections.abc import Hashable
from dataclasses import dataclass


@dataclass(frozen=True)
class Edge[T: Hashable]:
    """A cable of the topology: the edge `key` between the nodes x and y.

    The key tells parallel cables apart; it is 0 in graphs without parallel edges.
    """

    x: T
    y: T
    key: int = 0

    def ends(self) -> tuple[T, T]:
        return self.x, self.y

    def other(self, of: T) -> T:
        """The node at the other end of the cable than `of`."""
        return self.y if of == self.x else self.x
