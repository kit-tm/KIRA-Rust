from __future__ import annotations

from ns_emu.network import Cable

from kira_emu.emulation.node import KIRANode


class KIRALink:
    """A link of the topology as kirad sees it, between two nodes over one cable.

    Failing the link fails the cable: `down()` pulls it, `down(silent=True)` lets it
    hang (see `ns_emu.network.Cable`).
    """

    def __init__(self, node_x: KIRANode | None, node_y: KIRANode | None, cable: Cable):
        self._nodes = (node_x, node_y)
        self.cable = cable

    def __str__(self) -> str:
        return str(self.cable)

    def down(self, silent: bool = False) -> None:
        self.cable.down(silent)

    def up(self) -> None:
        self.cable.up()

    def is_up(self) -> bool:
        return self.cable.is_up()

    def is_down(self) -> bool:
        return not self.is_up()

    def hung(self) -> bool:
        return self.cable.hung()

    def is_local(self) -> bool:
        """Whether this host emulates both ends of the link."""
        return self.cable.is_local()

    def fails_silently(self) -> bool:
        """Whether the link is (or was last) down with the carrier of the nodes up, so
        kirad only notices the failure, and its repair, by the messages after tens of
        seconds.
        """
        return self.cable.fails_silently()

    def id(self, of: KIRANode) -> str | None:
        """Name of the link's interface in the node, None if it doesn't end there."""
        return self.cable.interface(of)
