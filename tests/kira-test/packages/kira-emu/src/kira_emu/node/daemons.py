from __future__ import annotations

from typing import TYPE_CHECKING

from kira_emu.services import DhtService, DnsService, KellydService, KiradService

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode
    from kira_emu.services import Service


class Daemons:
    """The daemons of a node; a new kind of daemon is a new `Service` here."""

    def __init__(self, node: KIRANode) -> None:
        self.kirad = KiradService(node)
        self.dht = DhtService(node)
        self.dns = DnsService(node)
        self.kellyd = KellydService(node)

    def all(self) -> list[Service]:
        """All daemons, those depending on others first, to stop them in order."""
        return [self.dns, self.dht, self.kellyd, self.kirad]
