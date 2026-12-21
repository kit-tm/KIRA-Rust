from __future__ import annotations

import argparse
from collections.abc import Hashable

from ns_emu.shell import with_argparser

from kira_emu.emulation.shell.util import StoreNode
from kira_emu.expected import SegmentConnection
from kira_emu.node import KIRANode


class BlockCommands:
    """Commands on the ways between members of segments: `block` and `unblock`,
    and the blocked pairs in `links`.
    """

    def no_cable_hint(self, x: Hashable, y: Hashable) -> str | None:
        if self._segment_links(x, y):
            return (
                "they share a segment: `block` stops the switch forwarding between them"
            )
        return None

    def more_links(self, x: Hashable | None) -> list[str]:
        """The pairs of segment members the switches don't forward between."""
        lines = []
        for link in self.test.blocked_links():
            a, b = link.nodes
            if x is not None and x not in self._tids(a, b):
                continue
            where = f" (blocked in {link.path.segment})"
            if link.blocked() == {a, b}:
                lines.append(f"{a:>3} -✗- {b:>3}{where}")
            else:
                [source] = link.blocked()
                other = b if source == a else a
                lines.append(f"{source:>3} -✗→ {other:>3}{where}")
        return lines

    def _segment_links(self, x: Hashable, y: Hashable) -> list[SegmentConnection]:
        """The ways between the nodes x and y through the segments they share."""
        link = self.test.logical.get(x, y)
        return link.segment_connections() if link is not None else []

    @property
    def _block_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Lets the switches drop the frames between two members of a segment,"
                " who keep their carrier and hear the others: a partial failure of"
                " the medium."
            )
        )
        parser.add_argument("x", action=StoreNode, node_view=self.test.topology.nodes)
        parser.add_argument("y", action=StoreNode, node_view=self.test.topology.nodes)
        parser.add_argument(
            "--one-way",
            action="store_true",
            help="only the frames from x to y (a unidirectional link)",
        )
        return parser

    @with_argparser("_block_parser")
    def do_block(self, args: argparse.Namespace) -> None:
        self._set_blocked(args, blocked=True)

    @property
    def _unblock_parser(self) -> argparse.ArgumentParser:
        parser = self._block_parser
        parser.description = "Lets the switches forward between two members again."
        return parser

    @with_argparser("_unblock_parser")
    def do_unblock(self, args: argparse.Namespace) -> None:
        self._set_blocked(args, blocked=False)

    def _set_blocked(self, args: argparse.Namespace, blocked: bool) -> None:
        x, y = args.x, args.y
        topology = self.test.topology
        links = self._segment_links(topology.tid(x), topology.tid(y))
        if not links:
            print(f"{x} and {y} share no segment")
            self._cmd_failed()
            return
        sources = [x] if args.one_way else [x, y]
        for link in links:
            for source in sources:
                if blocked:
                    link.block(source)
                else:
                    link.unblock(source)
        if not self.quiet:
            symbol = "✗" if blocked else "✔"
            arrow = "→" if args.one_way else "-"
            print(f"{x:>3} -{symbol}{arrow} {y:>3}")

    def _tids(self, *nodes: KIRANode) -> list[Hashable]:
        return [self.test.topology.tid(node) for node in nodes]
