from __future__ import annotations

from collections.abc import Iterator
from typing import TYPE_CHECKING

from kira_common.domain import (
    Path,
)
from kira_common.domain.forwarding import (
    FwdEntry,
    NodeIDEncapEntry,
    NodeIDFwdEntry,
    PathIDEntry,
    PathIDFwdEntry,
    PathIDSwapEntry,
)

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode


class PathSetups:
    """The paths kirad reports whose forwarding isn't set up in the node."""

    def __init__(self, node: KIRANode) -> None:
        self.node = node

    def missing_vicinity_path_setups(
        self,
    ) -> Iterator[PathIDEntry] | None:
        """Returns the missing PathID entries of the vicinity or None on errors."""
        # not a generator itself, otherwise returning None would only end the iteration
        vicinity_paths = self.node.reported.paths_vicinity()
        if vicinity_paths is None:
            return None
        return self._missing_vicinity_path_setups(vicinity_paths)

    def _missing_vicinity_path_setups(
        self, vicinity_paths: Iterator[Path]
    ) -> Iterator[PathIDEntry]:
        for path in vicinity_paths:
            in_path = Path([self.node.node_id, *path])
            out_path = path

            in_path_ip = in_path.to_path_ip()
            out_path_ip = out_path.to_path_ip()

            if self.node.forwarding.next_ip(in_path_ip) is None:
                yield PathIDSwapEntry(in_path, out_path)
            if (
                self.node.forwarding.next_hop(out_path_ip) is None
            ):  # TODO: figure out if we do penultimate hop popping (I don't think so)
                yield PathIDFwdEntry(out_path)

    def missing_pathsetups_rt(self) -> Iterator[FwdEntry] | None:
        """Returns the missing entries for routing table paths or None on errors."""
        # not a generator itself, otherwise returning None would only end the iteration
        rt_paths = self.node.reported.paths_routing_table()
        if rt_paths is None:
            return None
        return self._missing_pathsetups_rt(rt_paths)

    def _missing_pathsetups_rt(self, rt_paths: Iterator[Path]) -> Iterator[FwdEntry]:
        for path in rt_paths:
            dest = path.destination()
            ulneighbor = len(path) == 1
            dest_ip = dest.to_node_ip()

            if ulneighbor:
                # underlay neighbors don't need encapsulation routes
                if self.node.forwarding.next_ip(dest_ip) is None:
                    yield NodeIDFwdEntry(dest)
                continue

            # one PathIP per path segment
            first, second = path.segments()
            expected = [segment.to_path_ip() for segment in (first, second) if segment]
            if self.node.forwarding.encap_labels(dest_ip) != expected:
                yield NodeIDEncapEntry(dest, path)
            if self.node.forwarding.next_hop(first.to_path_ip()) is None:
                yield PathIDFwdEntry(first)
