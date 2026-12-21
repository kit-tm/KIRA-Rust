from collections.abc import Callable, Hashable, Mapping
from typing import Any

from ns_emu.netns import Namespace
from ns_emu.network.host import Host

# creates the namespace of a node: (tid, attributes, namespace id) -> namespace
NamespaceFactory = Callable[[Hashable, Mapping[str, Any], str], Namespace]


def plain_namespace(
    tid: Hashable, attributes: Mapping[str, Any], ns_id: str
) -> Namespace:
    _ = tid, attributes
    return Namespace(ns_id)


def plain_host(tid: Hashable, attributes: Mapping[str, Any], ns_id: str) -> Host:
    """A host named by its label."""
    _ = attributes
    return Host(ns_id, str(tid))
