from __future__ import annotations

from ns_emu.netns import Namespace
from ns_emu.network.cable import Cable


class ForeignCable(Cable):
    """A cable between two hosts emulated on other hosts of a cluster.

    It is assumed to be up: its state is controlled on the other hosts.
    """

    def __init__(self, host_x: str, host_y: str) -> None:
        self.hosts = (host_x, host_y)

    def __str__(self) -> str:
        return f"cable between hosts {self.hosts[0]} and {self.hosts[1]}"

    def _set_carrier(self, up: bool) -> None:
        raise RuntimeError(f"cable between hosts {self.hosts} is not local")

    def _set_dropping(self, drop: bool) -> None:
        raise RuntimeError(f"cable between hosts {self.hosts} is not local")

    def interface(self, of: Namespace) -> str | None:
        _ = of
        return None

    def is_local(self) -> bool:
        return False
