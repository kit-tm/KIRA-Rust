from __future__ import annotations

from abc import ABC, abstractmethod
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from kira_emu.emulation.node import KIRANode


class Connection(ABC):
    """One way between two kirad nodes over the network, e.g. a cable or the path
    through a segment. Its state is that of the network: nothing is stored here.
    """

    @property
    @abstractmethod
    def nodes(self) -> tuple[KIRANode | None, KIRANode | None]:
        """The nodes at its ends, None for nodes emulated on other hosts."""

    @abstractmethod
    def down(self, silent: bool = False) -> None:
        """Fails the connection: without carrier, or with the carrier kept if
        `silent`, so that kirad notices it only by missing messages.
        """

    @abstractmethod
    def up(self) -> None: ...

    @abstractmethod
    def is_up(self) -> bool: ...

    def is_down(self) -> bool:
        return not self.is_up()

    @abstractmethod
    def hung(self) -> bool:
        """Whether it drops all frames while the nodes keep their carrier."""

    @abstractmethod
    def is_local(self) -> bool:
        """Whether this host emulates both of its ends."""

    @abstractmethod
    def fails_silently(self) -> bool:
        """Whether it is (or was last) down with the carrier of the nodes up, so kirad
        only notices the failure, and its repair, by the messages after tens of
        seconds.
        """

    @abstractmethod
    def id(self, of: KIRANode) -> str | None:
        """Name of its interface in the node, None if it doesn't end there."""
