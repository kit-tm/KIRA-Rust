from __future__ import annotations

from collections.abc import Iterator
from dataclasses import dataclass, field
from functools import cached_property, singledispatchmethod
from typing import ClassVar

from kira_common.domain import NodeID, NodeIP, Path
from kira_common.node_config import NodeConfig
from networkx import Graph
from networkx.classes.reportviews import OutEdgeView
from ns_emu.topology import PhysicalTopology

from kira_emu.domain.segments import Segment, split_switches
from kira_emu.node import KIRANode

# TODO: This should probably reside in kira_common and be independent of NeST


@dataclass
class KIRANodeView[T: str | int]:
    _NODE_ID: ClassVar[str] = "node"
    _inner: KIRATopology[T]

    @singledispatchmethod
    def __getitem__(self, key: T | NodeID | NodeIP) -> KIRANode:
        _ = key
        raise NotImplementedError("__getitem__ only implemented for TID, NID and NIP")

    @__getitem__.register
    def by_tid(self, key: str | int) -> KIRANode:
        node = self._inner.topology.nodes[key][self._NODE_ID]
        if node is None:
            raise KeyError
        assert isinstance(node, KIRANode)
        return node

    @__getitem__.register
    def by_nid(self, key: NodeID) -> KIRANode:
        for n in self:
            if n.node_id == key:
                return n
        raise KeyError

    @__getitem__.register
    def by_nip(self, key: NodeIP) -> KIRANode:
        for n in self:
            if n.node_id.to_node_ip() == key:
                return n
        raise KeyError

    def by_name(self, key: str) -> KIRANode | None:
        tid = self._inner._name_tid_mapping.get(key)
        if tid is None:
            return None
        return self[tid]

    def get[D](self, key: T | NodeID | NodeIP | str, default: D = None) -> KIRANode | D:
        try:
            return self[key]
        except KeyError:
            return default

    def __setitem__(self, key: T, value: KIRANode) -> None:
        self._inner.topology.nodes[key][self._NODE_ID] = value
        self._inner._name_tid_mapping[value.name] = key

    def __delitem__(self, key: T) -> None:
        name = self[T].name
        del self._inner._name_tid_mapping[name]
        del self._inner.topology.nodes[key][self._NODE_ID]

    def __iter__(self) -> Iterator[KIRANode]:  # all initialized KIRANodes
        for _, node in self._inner.topology.nodes.data(self._NODE_ID):
            if node is not None:
                assert isinstance(node, KIRANode)
                yield node


@dataclass
class KIRATopology[T: str | int]:
    """The topology of the kirad nodes (see `kira_emu.expected` for its state).

    `topology` is the graph as kirad should see it: given a graph with switches (see
    `kira_emu.domain.segments`), the members of each segment are connected to each
    other and the switches are left out. `physical` is the graph as given.
    """

    _CONFIG_ID: ClassVar[str] = "config"
    topology: Graph
    physical: Graph = field(init=False, repr=False, compare=False)
    segments: dict[str, Segment[T]] = field(init=False, repr=False, compare=False)

    def __post_init__(self):
        self.physical = self.topology
        self.topology, segments = split_switches(self.physical)
        self.segments = {segment.name: segment for segment in segments}
        # init config
        for tid, raw_cfg in self.topology.nodes(data=self._CONFIG_ID, default={}):
            cfg = NodeConfig(**raw_cfg)
            self.topology.nodes[tid][self._CONFIG_ID] = cfg

    _name_tid_mapping: dict[str, T] = field(
        init=False,
        compare=False,  # no need since name is also stored in the Graph
        default_factory=dict,
    )

    def tid(self, node: KIRANode) -> T | None:
        name = node.name
        return self._name_tid_mapping.get(name)

    @cached_property
    def nodes(self) -> KIRANodeView[T]:
        return KIRANodeView(self)

    def tid_of(self, key: T | NodeID | NodeIP) -> T:
        """The topology id of the node with the id, NodeID or NodeIP, KeyError if
        there is none. Nodes emulated on other hosts have one as well.
        """
        if isinstance(key, NodeID):
            matches = (tid for tid, cfg in self.configs() if cfg.node_id == key)
        elif isinstance(key, NodeIP):
            matches = (tid for tid, cfg in self.configs() if NodeIP(cfg.ipv6) == key)
        elif key in self.topology:
            return key
        else:
            raise KeyError(key)
        tid = next(matches, None)
        if tid is None:
            raise KeyError(key)
        return tid

    def configs(self) -> Iterator[tuple[T, NodeConfig]]:
        for tid, cfg in self.topology.nodes.data(self._CONFIG_ID):
            assert isinstance(cfg, NodeConfig)
            yield (tid, cfg)

    def edges(self) -> OutEdgeView:
        return self.topology.edges

    @cached_property
    def physical_topology(self) -> PhysicalTopology[T]:
        """The nodes by kind and the cables of the graph as given."""
        return PhysicalTopology(self.physical)

    def name(self, tid: T) -> str:
        """Name of the node, also of nodes emulated on other hosts."""
        cfg = self.topology.nodes[tid][self._CONFIG_ID]
        assert isinstance(cfg, NodeConfig)
        return cfg.name

    def display(self, key: T | NodeID | NodeIP) -> str:
        """Name of the node with the topology id, NodeID or NodeIP, or `???`."""
        try:
            return self.name(self.tid_of(key))
        except KeyError:
            return "???"

    def display_path(self, path: Path | None) -> str:
        """The names of the nodes of the path, `???` for an unknown path."""
        if path is None:
            return "???"
        return ", ".join(self.display(hop) for hop in path)

    def is_local(self, tid: T) -> bool:
        """Whether the node is emulated on this host."""
        return self.nodes.get(tid) is not None
