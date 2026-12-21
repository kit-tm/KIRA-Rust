from __future__ import annotations

import logging
from collections.abc import Callable, Hashable, Sequence

from ns_emu import netns
from ns_emu.netns import Namespace
from ns_emu.network.builders import NodeBuilder
from ns_emu.network.cable import Cable
from ns_emu.network.defaults import default_builders, default_factories, default_steps
from ns_emu.network.emulated_segment import EmulatedSegment
from ns_emu.network.factories import CableFactory
from ns_emu.network.interface_names import InterfaceNames
from ns_emu.network.setup import SetupStep
from ns_emu.network.setup_plan import SetupPlan
from ns_emu.network.switch import Switch
from ns_emu.topology import Edge, PhysicalTopology, TopologyError

logger = logging.getLogger(__name__)


class Network[T: Hashable]:
    """The emulated network of a physical topology: hosts, switches and cables.

    Made of exchangeable parts, so new kinds of nodes, cables and setup need no
    change here:

    - a `NodeBuilder` per kind of node creates its device (and its namespace by a
      factory of the builder),
    - the first `CableFactory` that accepts an edge creates its cable,
    - the `SetupStep`s run in order on `setup()`.

    Only the hosts `is_local` says are emulated here, the others on other hosts of a
    cluster. Every namespace's id starts with `prefix`.
    """

    def __init__(
        self,
        topology: PhysicalTopology[T],
        prefix: str,
        *,
        is_local: Callable[[T], bool] | None = None,
        builders: Sequence[NodeBuilder] | None = None,
        factories: Sequence[CableFactory] | None = None,
        steps: Sequence[SetupStep] | None = None,
        names: InterfaceNames | None = None,
    ) -> None:
        self.topology = topology
        self.prefix = prefix
        self._is_local = is_local or (lambda _tid: True)
        builders = builders if builders is not None else default_builders()
        self._builders = {builder.kind: builder for builder in builders}
        self._factories = list(
            factories if factories is not None else default_factories()
        )
        self.steps = list(steps if steps is not None else default_steps())
        self.names = names or InterfaceNames()
        self.plan = SetupPlan()
        self.namespaces: list[Namespace] = []
        self.hosts: dict[T, Namespace] = {}
        self.switches: dict[T, Switch] = {}
        self.segments: dict[str, EmulatedSegment] = {}
        self.cables: dict[tuple[T, T, int], Cable] = {}
        self._host_index: dict[T, int] = {}

    def setup(self) -> None:
        for step in self.steps:
            logger.debug(f"Setup: {type(step).__name__}")
            step.run(self)

    def close(self) -> None:
        """Deletes the namespaces, which removes their interfaces as well."""
        netns.delete(self.namespaces)

    def is_local(self, tid: T) -> bool:
        return self._is_local(tid)

    def is_local_host(self, tid: T) -> bool:
        return tid in self.hosts

    def host_index(self, tid: T) -> int:
        """The number of the host among the hosts emulated here."""
        return self._host_index[tid]

    def add_host(self, tid: T, ns: Namespace) -> None:
        self._host_index[tid] = len(self.hosts)
        self.hosts[tid] = ns
        self.namespaces.append(ns)

    def add_switch(self, tid: T, switch: Switch) -> None:
        self.switches[tid] = switch
        self.namespaces.append(switch.ns)

    def builder_for(self, tid: T) -> NodeBuilder:
        kind = self.topology.kind(tid)
        if kind not in self._builders:
            raise TopologyError(f"no builder for node {tid} of kind {kind}")
        return self._builders[kind]

    def factory_for(self, edge: Edge[T]) -> CableFactory | None:
        return next((f for f in self._factories if f.accepts(self, edge)), None)

    def segment_of(self, switch: T) -> EmulatedSegment:
        return next(s for s in self.segments.values() if switch in s.switches)

    def segment_index(self, segment: EmulatedSegment) -> int:
        return list(self.segments.values()).index(segment)

    def cable(self, x: T, y: T, key: int = 0) -> Cable | None:
        """The cable `key` between x and y, in either order."""
        return self.cables.get((x, y, key)) or self.cables.get((y, x, key))

    def cables_of(self, x: T) -> list[tuple[T, int, Cable]]:
        """The cables of x: (other end, key, cable)."""
        return [
            (b if a == x else a, key, cable)
            for (a, b, key), cable in self.cables.items()
            if x in (a, b)
        ]
