from __future__ import annotations

import pathlib
from collections.abc import Hashable, Iterable, Iterator, Mapping, Sequence
from functools import cached_property
from typing import Any

import networkx as nx

from ns_emu.topology.edge import Edge
from ns_emu.topology.host_kind import HostKind
from ns_emu.topology.no_self_links import NoSelfLinks
from ns_emu.topology.no_switch_loops import NoSwitchLoops
from ns_emu.topology.node_kind import NodeKind
from ns_emu.topology.segment import Segment
from ns_emu.topology.segmentation import find_segments
from ns_emu.topology.switch_kind import SwitchKind
from ns_emu.topology.topology_rule import TopologyRule


def default_kinds() -> list[NodeKind]:
    return [SwitchKind(), HostKind()]


def default_rules() -> list[TopologyRule]:
    return [NoSelfLinks(), NoSwitchLoops()]


class PhysicalTopology[T: Hashable]:
    """The nodes of the network by kind, and the cables between them.

    Checks the topology on creation and raises TopologyError if it can't be emulated.
    `kinds` are asked in order, the first that matches a node decides its kind.
    """

    def __init__(
        self,
        graph: nx.Graph,
        kinds: Sequence[NodeKind] | None = None,
        rules: Sequence[TopologyRule] | None = None,
    ) -> None:
        self.graph = graph
        self._kinds = list(kinds) if kinds is not None else default_kinds()
        self._kind_of: dict[T, NodeKind] = {
            tid: self._classify(attributes)
            for tid, attributes in graph.nodes(data=True)
        }
        for tid, kind in self._kind_of.items():
            kind.check(tid, graph.nodes[tid])
        for rule in rules if rules is not None else default_rules():
            rule.check(self)

    @classmethod
    def from_gml(cls, path: pathlib.Path, **kwargs: Any) -> PhysicalTopology:
        return cls(nx.read_gml(path), **kwargs)

    def _classify(self, attributes: Mapping[str, Any]) -> NodeKind:
        return next(kind for kind in self._kinds if kind.matches(attributes))

    def kind(self, tid: T) -> str:
        return self._kind_of[tid].name

    def nodes_of_kind(self, name: str) -> list[T]:
        return [tid for tid, kind in self._kind_of.items() if kind.name == name]

    def hosts(self) -> list[T]:
        return self.nodes_of_kind(HostKind.name)

    def switches(self) -> list[T]:
        return self.nodes_of_kind(SwitchKind.name)

    def is_switch(self, tid: T) -> bool:
        return self.kind(tid) == SwitchKind.name

    def attributes(self, tid: T) -> Mapping[str, Any]:
        return self.graph.nodes[tid]

    def edges(self, nbunch: T | Iterable[T] | None = None) -> Iterator[Edge[T]]:
        """The cables (of the nodes in `nbunch`), as seen from those nodes."""
        if self.graph.is_multigraph():
            for x, y, key in self.graph.edges(nbunch, keys=True):
                yield Edge(x, y, key)
        else:
            for x, y in self.graph.edges(nbunch):
                yield Edge(x, y)

    def edge_attributes(self, edge: Edge[T]) -> Mapping[str, Any]:
        if self.graph.is_multigraph():
            return self.graph.edges[edge.x, edge.y, edge.key]
        return self.graph.edges[edge.x, edge.y]

    @cached_property
    def segments(self) -> list[Segment[T]]:
        return find_segments(self)
