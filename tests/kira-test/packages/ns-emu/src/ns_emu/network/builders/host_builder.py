from __future__ import annotations

from collections.abc import Hashable
from typing import TYPE_CHECKING

from ns_emu.network.builders.namespace_factory import NamespaceFactory, plain_namespace
from ns_emu.network.builders.node_builder import NodeBuilder
from ns_emu.topology import HostKind

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class HostBuilder(NodeBuilder):
    """A host emulated here: a namespace of the factory, which may run software in it
    (e.g. a subclass of `Namespace` that starts daemons).
    """

    kind = HostKind.name

    def __init__(self, namespace_factory: NamespaceFactory = plain_namespace) -> None:
        self.namespace_factory = namespace_factory

    def build(self, network: Network, tid: Hashable) -> None:
        if not network.is_local(tid):
            return
        ns_id = f"{network.prefix}-{len(network.hosts)}"
        attributes = network.topology.attributes(tid)
        network.add_host(tid, self.namespace_factory(tid, attributes, ns_id))
