from __future__ import annotations

from typing import TYPE_CHECKING

from kira_emu.expected.segment_connection import SegmentConnection

if TYPE_CHECKING:
    from kira_emu.emulation.node import KIRANode
    from kira_emu.expected.connection import Connection


class Link:
    """The edge between two kirad nodes in the topology kirad should see: up while one
    of its connections (cables, paths through segments) is up.

    `down()` and `up()` act on all connections, `down(silent=True)` fails them
    silently (see `Connection.down`).
    """

    def __init__(self, connections: list[Connection]) -> None:
        self.connections = connections

    def __str__(self) -> str:
        if len(self.connections) == 1:
            return str(self.connections[0])
        return f"bundle of {len(self.connections)} connections"

    def down(self, silent: bool = False) -> None:
        for connection in self.connections:
            connection.down(silent)

    def up(self) -> None:
        for connection in self.connections:
            connection.up()

    def is_up(self) -> bool:
        return any(connection.is_up() for connection in self.connections)

    def is_down(self) -> bool:
        return not self.is_up()

    def is_local(self) -> bool:
        return all(connection.is_local() for connection in self.connections)

    def fails_silently(self) -> bool:
        return any(connection.fails_silently() for connection in self.connections)

    def hung(self) -> bool:
        return not self.is_up() and all(c.hung() for c in self.connections)

    def id(self, of: KIRANode) -> str | None:
        """The interface of the first connection up, of the first one if none is."""
        ups = [c for c in self.connections if c.is_up()] or self.connections
        return ups[0].id(of)

    def segment_connections(self) -> list[SegmentConnection]:
        return [c for c in self.connections if isinstance(c, SegmentConnection)]

    def block(self, source: KIRANode) -> None:
        """Drops the frames of `source` to the other node in all segments they share
        (see `SegmentConnection.block`).
        """
        segments = self.segment_connections()
        if not segments:
            raise ValueError(f"{self} has no segment to block")
        for connection in segments:
            connection.block(source)

    def unblock(self, source: KIRANode) -> None:
        for connection in self.segment_connections():
            connection.unblock(source)

    def blocked(self) -> set[KIRANode]:
        """The nodes whose frames to the other node are dropped in a segment."""
        return {node for c in self.segment_connections() for node in c.blocked()}
