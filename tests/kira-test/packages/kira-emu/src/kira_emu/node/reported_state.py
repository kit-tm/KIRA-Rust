from __future__ import annotations

from collections.abc import Iterator
from itertools import chain
from typing import TYPE_CHECKING

import networkx as nx
from kira_common.domain import (
    VICINITY_RADIUS,
    NodeID,
    Path,
    PathID,
)
from networkx import Graph

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode


class ReportedState:
    """What kirad of a node reports about its routing table and vicinity."""

    def __init__(self, node: KIRANode) -> None:
        self.node = node

    def paths_routing_table(self) -> Iterator[Path] | None:
        """Returns an iterator over all active routing table paths."""
        routing_table = self.node.kirad.routing_table()
        if routing_table is None:
            return None

        contacts = chain(
            (c for bucket in routing_table["buckets"] for c in bucket["contacts"]),
            routing_table["protected"],
        )
        for contact in contacts:
            if contact["path"]:
                yield Path(NodeID.fromhex(node_id) for node_id in contact["path"])

    def contacts(self) -> Iterator[NodeID] | None:
        """Returns an iterator over all contacts in the routing table."""
        paths_rt = self.paths_routing_table()
        if paths_rt is None:
            return None

        yield from (path[-1] for path in paths_rt)

    def vicinity_graph(self) -> Graph | None:
        """
        Returns the vicinity graph of the node.

        The topology-IDs of the Graph are NodeIDs.
        """

        view = self.node.kirad.vicinity_graph()
        if view is None:
            return None

        vicinity_graph = Graph()
        for node in view["nodes"]:
            node_id = NodeID.fromhex(node["id"])
            vicinity_graph.add_node(node_id)
            for neighbor in node["neighbors"]:
                vicinity_graph.add_edge(node_id, NodeID.fromhex(neighbor))
        return vicinity_graph

    def paths_vicinity(self) -> Iterator[Path] | None:
        root = self.node.node_id  # we are the root of our vicinity graph
        vicinity_graph = self.vicinity_graph()
        if vicinity_graph is None:
            return None

        for v in vicinity_graph:
            if v == root:
                continue

            yield from (
                Path(path[1:])  # exclude root
                for path in nx.all_simple_paths(
                    vicinity_graph, root, v, cutoff=VICINITY_RADIUS
                )
            )

    # FIXME: Only consider nodes in the vicinity graph
    # if they where synced aka have a vicinity_ssn
    def vicinity(self) -> Iterator[NodeID] | None:
        vicinity_graph = self.vicinity_graph()
        if vicinity_graph is None:
            return None
        yield from (node for node in vicinity_graph if node != self.node.node_id)

    def vicinity_edges(self) -> Iterator[tuple[NodeID, NodeID]] | None:
        vicinity_graph = self.vicinity_graph()
        if vicinity_graph is None:
            return None
        yield from vicinity_graph.edges

    def path(self, of: PathID) -> Path | None:
        """
        Translate a PathIP into its corresponding path of NodeIDs.

        If the node doesn't know the Path to the PathIP None is returned.
        """

        # usually a path used is in some routing table
        # but just to be sure we check the vicinity too
        paths_rt = self.paths_routing_table() or []
        paths_vicinity = self.paths_vicinity() or []
        paths = chain(paths_rt, paths_vicinity)

        for path in paths:
            if of == path.to_path_id():
                return path
        return None
