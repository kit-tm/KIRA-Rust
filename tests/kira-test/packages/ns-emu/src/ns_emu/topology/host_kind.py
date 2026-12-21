from collections.abc import Mapping
from typing import Any

from ns_emu.topology.node_kind import NodeKind


class HostKind(NodeKind):
    """A host: its own network namespace. Every node no other kind matches.

    Its attributes are left to the software that runs on it.
    """

    name = "host"

    def matches(self, attributes: Mapping[str, Any]) -> bool:
        _ = attributes
        return True
