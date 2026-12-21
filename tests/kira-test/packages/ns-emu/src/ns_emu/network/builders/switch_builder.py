from __future__ import annotations

from collections.abc import Hashable
from typing import TYPE_CHECKING

from ns_emu.network.builders.namespace_factory import NamespaceFactory, plain_namespace
from ns_emu.network.builders.node_builder import NodeBuilder
from ns_emu.network.switch import BRIDGE, Switch
from ns_emu.topology import SwitchKind, bridge_options

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class SwitchBuilder(NodeBuilder):
    """A switch: a bridge `br0` in a namespace of its own, with the bridge options of
    the switch's attributes.
    """

    kind = SwitchKind.name

    def __init__(self, namespace_factory: NamespaceFactory = plain_namespace) -> None:
        self.namespace_factory = namespace_factory

    def build(self, network: Network, tid: Hashable) -> None:
        attributes = network.topology.attributes(tid)
        ns_id = f"{network.prefix}-s{len(network.switches)}"
        ns = self.namespace_factory(tid, attributes, ns_id)
        network.add_switch(tid, Switch(tid, ns))
        network.plan.bridges[ns] = bridge_options(attributes)
        network.plan.add_interface(ns, BRIDGE)
