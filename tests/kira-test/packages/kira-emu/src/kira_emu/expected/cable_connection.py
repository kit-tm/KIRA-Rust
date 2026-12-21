from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.network import Cable

from kira_emu.expected.connection import Connection

if TYPE_CHECKING:
    from kira_emu.emulation.node import KIRANode


class CableConnection(Connection):
    """Two kirad nodes connected by one cable: failing the connection fails the
    cable, `down()` pulls it and `down(silent=True)` lets it hang (see
    `ns_emu.network.Cable`).
    """

    def __init__(
        self, node_x: KIRANode | None, node_y: KIRANode | None, cable: Cable
    ) -> None:
        self._nodes = (node_x, node_y)
        self.cable = cable

    def __str__(self) -> str:
        return str(self.cable)

    @property
    def nodes(self) -> tuple[KIRANode | None, KIRANode | None]:
        return self._nodes

    def down(self, silent: bool = False) -> None:
        self.cable.down(silent)

    def up(self) -> None:
        self.cable.up()

    def is_up(self) -> bool:
        return self.cable.is_up()

    def hung(self) -> bool:
        return self.cable.hung()

    def is_local(self) -> bool:
        return self.cable.is_local()

    def fails_silently(self) -> bool:
        return self.cable.fails_silently()

    def id(self, of: KIRANode) -> str | None:
        return self.cable.interface(of)
