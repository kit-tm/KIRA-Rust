from collections.abc import Hashable, Mapping
from typing import Any

from ns_emu.topology.bridge_options import SWITCH_ATTRIBUTES, SWITCH_KEY
from ns_emu.topology.errors import TopologyError
from ns_emu.topology.node_kind import NodeKind


class SwitchKind(NodeKind):
    """An L2 switch: a node with `switch 1`, emulated as a Linux bridge."""

    name = "switch"

    def matches(self, attributes: Mapping[str, Any]) -> bool:
        return bool(attributes.get(SWITCH_KEY))

    def check(self, tid: Hashable, attributes: Mapping[str, Any]) -> None:
        unknown = set(attributes) - SWITCH_ATTRIBUTES
        if unknown:
            raise TopologyError(
                f"switch {tid} has unknown attributes {sorted(unknown)}"
            )
