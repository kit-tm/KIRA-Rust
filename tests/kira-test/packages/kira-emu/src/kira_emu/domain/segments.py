"""Switched segments and parallel links of a topology.

A GML node with `switch 1` (and without `config`) is an L2 switch, emulated as a Linux
bridge. Its edges to kirad nodes are switch ports; edges between switches are trunks
that join their switches to one segment (one L2 broadcast domain). Edges between kirad
nodes stay point-to-point links (veth pairs).

Two nodes may be connected more than once: by parallel point-to-point links (a GML
graph with `multigraph 1`), by a link and a segment, by several segments, or by a
segment in which a node has several ports.

kirad sees every other member of a segment as a direct neighbor, so the topology as
kirad should see it (`split_switches`) has one edge between every two nodes that share
a segment or a link, and no switches. That graph is the ground truth for vicinities,
paths and hop counts; each edge lists the physical links it stands for (`LINKS_KEY`).

Optional attributes of a switch configure the bridge (times in seconds):

- `snooping 0|1`: MLD snooping (default 0, like an unmanaged switch)
- `querier 0|1`: the bridge sends MLD queries itself
- `query_interval`, `query_response_interval`, `membership_interval`,
  `querier_interval`, `startup_query_interval`, `last_member_interval`
"""

from __future__ import annotations

import itertools
from collections.abc import Hashable, Iterator, Mapping
from dataclasses import dataclass, field
from typing import Any

import networkx as nx

SWITCH_KEY = "switch"
# the attribute of the logical edges with their physical links
LINKS_KEY = "links"

# GML attribute -> option of `ip link add type bridge`, a time in centiseconds
_TIMER_OPTIONS = {
    "query_interval": "mcast_query_interval",
    "query_response_interval": "mcast_query_response_interval",
    "membership_interval": "mcast_membership_interval",
    "querier_interval": "mcast_querier_interval",
    "startup_query_interval": "mcast_startup_query_interval",
    "last_member_interval": "mcast_last_member_interval",
}
_FLAG_OPTIONS = {"snooping": "mcast_snooping", "querier": "mcast_querier"}
_KNOWN_ATTRIBUTES = {SWITCH_KEY, "label", *_TIMER_OPTIONS, *_FLAG_OPTIONS}


class TopologyError(ValueError):
    """The GML topology can't be emulated."""


def is_switch(attributes: Mapping[str, Any]) -> bool:
    return bool(attributes.get(SWITCH_KEY))


def bridge_options(attributes: Mapping[str, Any]) -> list[str]:
    """Arguments of `ip link add <name> type bridge` for the switch's attributes.

    STP stays off (redundant L2 paths are rejected), and MLD snooping is off unless
    the switch enables it.
    """
    flags = {"mcast_snooping": "0"}
    for attribute, option in _FLAG_OPTIONS.items():
        if attribute in attributes:
            flags[option] = "1" if attributes[attribute] else "0"
    options = ["stp_state", "0"]
    for option, value in flags.items():
        options += [option, value]
    for attribute, option in _TIMER_OPTIONS.items():
        if attribute in attributes:
            options += [option, str(round(float(attributes[attribute]) * 100))]
    return options


def edge_links[T](data: Mapping[str, Any]) -> list[PointToPoint | SegmentPath[T]]:
    """The physical links of an edge of the topology as kirad sees it."""
    return data.get(LINKS_KEY, [PointToPoint()])


def physical_edges[T](
    graph: nx.Graph, nbunch: T | None = None
) -> Iterator[tuple[T, T, int]]:
    """The edges with their keys, 0 for graphs without parallel edges."""
    if graph.is_multigraph():
        yield from graph.edges(nbunch, keys=True)
    else:
        for x, y in graph.edges(nbunch):
            yield x, y, 0


@dataclass(frozen=True)
class Port[T: Hashable]:
    """The port of a node at a switch, the physical edge `key` between them."""

    node: T
    switch: T
    key: int = 0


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


@dataclass
class Segment[T: Hashable]:
    """The switches joined by trunks, and the ports of the nodes at them."""

    name: str
    switches: list[T]
    trunks: list[tuple[T, T, int]]
    ports: list[Port[T]] = field(default_factory=list)

    @property
    def members(self) -> list[T]:
        return list(dict.fromkeys(port.node for port in self.ports))

    def ports_of(self, node: T) -> list[Port[T]]:
        return [port for port in self.ports if port.node == node]

    def switch_path(self, a: Port[T], b: Port[T]) -> list[T]:
        """The switches a frame from port a to port b passes, in order."""
        graph = nx.Graph()
        graph.add_nodes_from(self.switches)
        graph.add_edges_from((x, y) for x, y, _ in self.trunks)
        return nx.shortest_path(graph, a.switch, b.switch)

    def paths(self) -> Iterator[SegmentPath[T]]:
        """The ways between ports of different members."""
        for a, b in itertools.combinations(self.ports, 2):
            if a.node != b.node:
                yield SegmentPath(self.name, (a, b))


def _check_switches(physical: nx.Graph, switches: list) -> None:
    """Raises TopologyError for switches with a `config` or unknown attributes, and
    for redundant L2 paths (no STP).
    """

    # check for unknown arguments
    for tid in switches:
        data = physical.nodes[tid]
        if "config" in data:
            raise TopologyError(f"switch {tid} has a config: switches run no kirad")
        unknown = set(data) - _KNOWN_ATTRIBUTES
        if unknown:
            raise TopologyError(
                f"switch {tid} has unknown attributes {sorted(unknown)}"
            )

    # detect cycles in trunk (no STP performed by switches)
    trunk_graph = physical.subgraph(switches)
    if switches and not nx.is_forest(trunk_graph):
        cycle = nx.find_cycle(trunk_graph)
        raise TopologyError(
            f"switches form a loop {cycle}: redundant L2 paths need STP,"
            " which the emulation doesn't support"
        )


def _segments(physical: nx.Graph, switches: list) -> list[Segment]:
    """The segments of the switches joined by trunks, with their ports."""

    switch_set = set(switches)
    trunk_graph = physical.subgraph(switches)
    components = sorted(  # sorted to keep deterministic
        (sorted(c, key=str) for c in nx.connected_components(trunk_graph)),
        key=lambda c: str(c[0]),
    )

    segments = []
    for component in components:
        segment = Segment(
            name=str(component[0]),
            switches=component,
            trunks=list(physical_edges(trunk_graph.subgraph(component))),
        )
        for switch in component:
            for _, member, key in physical_edges(physical, switch):
                if member not in switch_set:
                    segment.ports.append(Port(member, switch, key))
        segments.append(segment)
    return segments


def split_switches[T: Hashable](
    physical: nx.Graph,
) -> tuple[nx.Graph, list[Segment]]:
    """The topology as kirad sees it, and the segments of the switches.

    Without switches and parallel links, that is the given graph itself. Otherwise a
    new graph with the attributes of the kirad nodes and one edge between every two
    nodes with links or segments in common, which lists them (`LINKS_KEY`).

    Raises TopologyError for topologies that can't be emulated: switches with a
    `config` or unknown attributes, redundant L2 paths (no STP), and links of a node
    to itself.
    """

    switches = [tid for tid, data in physical.nodes(data=True) if is_switch(data)]
    if not switches and not physical.is_multigraph():
        return physical, []
    _check_switches(physical, switches)

    switch_set = set(switches)
    logical = nx.Graph()
    logical.add_nodes_from(
        (tid, data) for tid, data in physical.nodes(data=True) if tid not in switch_set
    )

    def add_link(x: T, y: T, link: PointToPoint | SegmentPath[T]) -> None:
        if not logical.has_edge(x, y):
            logical.add_edge(x, y, **{LINKS_KEY: []})
        logical.edges[x, y][LINKS_KEY].append(link)

    for x, y, key in physical_edges(physical):
        if x in switch_set or y in switch_set:
            continue
        if x == y:
            raise TopologyError(f"node {x} has a link to itself")
        add_link(x, y, PointToPoint(key))
        edge = (x, y, key) if physical.is_multigraph() else (x, y)
        edge_attrs = physical.edges[edge]
        logical.edges[x, y].update(edge_attrs)

    segments = _segments(physical, switches)
    for segment in segments:
        for path in segment.paths():
            a, b = path.ports
            add_link(a.node, b.node, path)
    return logical, segments
