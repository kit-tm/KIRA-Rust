from __future__ import annotations

from abc import ABC, abstractmethod
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class SetupStep(ABC):
    """One step of setting up a network."""

    @abstractmethod
    def run(self, network: Network) -> None: ...
