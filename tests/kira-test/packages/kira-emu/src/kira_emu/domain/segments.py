"""The topology as kirad should see it, derived from the physical topology.

kirad sees every other member of a segment as a direct neighbor, so the topology as
kirad should see it (`split_switches`) has one edge between every two nodes that share
a segment or a link, and no switches. That graph is the ground truth for vicinities,
paths and hop counts; each edge lists the physical links it stands for (`LINKS_KEY`).

Two nodes may be connected more than once: by parallel point-to-point links (a GML
graph with `multigraph 1`), by a link and a segment, by several segments, or by a
segment in which a node has several ports.
"""

from __future__ import annotations

import itertools
from collections.abc import Hashable, Iterator
from dataclasses import dataclass

import networkx as nx
from ns_emu.topology import PhysicalTopology, Port, Segment

# the attribute of the logical edges with their physical links
LINKS_KEY = "phy_links"


@dataclass(frozen=True)
class PointToPoint:
    """A link of two nodes, the physical edge `key` between them."""

    key: int = 0


@dataclass(frozen=True)
class SegmentPath[T: Hashable]:
    """The way between ports of two members through their segment."""

    segment: str
    ports: tuple[Port[T], Port[T]]

    def port(self, of: T) -> Port[T]:
        return next(p for p in self.ports if p.node == of)


def segment_paths[T: Hashable](segment: Segment[T]) -> Iterator[SegmentPath[T]]:
    """The ways between ports of different members of the segment."""
    for a, b in itertools.combinations(segment.ports, 2):
        if a.node != b.node:
            yield SegmentPath(segment.name, (a, b))


def split_switches[T: Hashable](
    physical: nx.Graph,
) -> tuple[nx.Graph, list[Segment]]:
    """The topology as kirad sees it, and the segments of the switches.

    Without switches and parallel links, that is the given graph itself. Otherwise a
    new graph with the attributes of the kirad nodes and one edge between every two
    nodes with links or segments in common, which lists them (`LINKS_KEY`).

    Raises TopologyError for topologies that can't be emulated (see
    `ns_emu.topology`).
    """
    topology = PhysicalTopology(physical)
    switches = set(topology.switches())
    if not switches and not physical.is_multigraph():
        return physical, []

    logical = nx.Graph()
    logical.add_nodes_from((tid, physical.nodes[tid]) for tid in topology.hosts())

    def add_link(x: T, y: T, link: PointToPoint | SegmentPath[T]) -> None:
        if not logical.has_edge(x, y):
            logical.add_edge(x, y, **{LINKS_KEY: []})
        logical.edges[x, y][LINKS_KEY].append(link)

    for edge in topology.edges():
        if edge.x not in switches and edge.y not in switches:
            add_link(edge.x, edge.y, PointToPoint(edge.key))

    for segment in topology.segments:
        for path in segment_paths(segment):
            a, b = path.ports
            add_link(a.node, b.node, path)
    return logical, topology.segments
