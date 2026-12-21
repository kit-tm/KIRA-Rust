from __future__ import annotations

from dataclasses import dataclass

from ns_emu.netns.namespace import Namespace


@dataclass(frozen=True)
class Veth:
    """A veth pair from interface `if_x` in `ns_x` to `if_y` in `ns_y`."""

    ns_x: Namespace
    if_x: str
    ns_y: Namespace
    if_y: str

    def ends(self) -> tuple[tuple[Namespace, str], tuple[Namespace, str]]:
        return (self.ns_x, self.if_x), (self.ns_y, self.if_y)

    def set_up(self, up: bool) -> None:
        state = "up" if up else "down"
        for ns, ifname in self.ends():
            ns.ip("link", "set", "dev", ifname, state)
