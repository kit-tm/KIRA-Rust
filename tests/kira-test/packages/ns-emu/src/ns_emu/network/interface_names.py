from __future__ import annotations

from collections.abc import Hashable

from ns_emu.netns import Namespace, valid_ifname


class InterfaceNames:
    """The names of the interfaces of cables.

    In a host, named after the other end (`n<x>n<y>`, `_<key>` for parallel cables)
    while that fits the 15 characters of Linux, numbered otherwise. In a bridge,
    ports (`p<n>`) and trunks (`t<n>`) are numbered per bridge from 1 (`br0` is 0).
    """

    def __init__(self) -> None:
        self._bridge_counts: dict[Namespace, int] = {}

    @staticmethod
    def _suffix(key: int) -> str:
        return f"_{key}" if key else ""

    def host_pair(
        self, x: Hashable, y: Hashable, x_index: int, y_index: int, key: int
    ) -> tuple[str, str]:
        """The names of a veth's ends in host x and in host y."""
        suffix = self._suffix(key)
        if_x, if_y = f"n{x}n{y}{suffix}", f"n{y}n{x}{suffix}"
        if valid_ifname(if_x) and valid_ifname(if_y):
            return if_x, if_y
        return f"i{y_index}{suffix}", f"i{x_index}{suffix}"

    def host_port(
        self, node: Hashable, switch: Hashable, key: int, fallback: str
    ) -> str:
        """The name of the host's end of its cable to a switch."""
        name = f"n{node}n{switch}{self._suffix(key)}"
        return name if valid_ifname(name) else fallback

    def bridge_side(self, ns: Namespace, prefix: str) -> str:
        """The next name of a port (`p`) or trunk (`t`) of the bridge in `ns`."""
        number = self._bridge_counts.get(ns, 0) + 1
        self._bridge_counts[ns] = number
        return f"{prefix}{number}"
