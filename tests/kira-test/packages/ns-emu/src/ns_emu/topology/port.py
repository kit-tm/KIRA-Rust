from __future__ import annotations

from collections.abc import Hashable
from dataclasses import dataclass


@dataclass(frozen=True)
class Port[T: Hashable]:
    """The port of a node at a switch: the edge `key` between them."""

    node: T
    switch: T
    key: int = 0
