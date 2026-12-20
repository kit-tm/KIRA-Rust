from __future__ import annotations

from kira_emu.emulation.node import KIRANode
from kira_emu.netns import Veth


class KIRALink:
    """A link between two nodes emulated on this host, as a veth pair."""

    _is_up: bool

    def __init__(self, node_x: KIRANode, node_y: KIRANode, veth: Veth) -> None:
        self._nodes = (node_x, node_y)
        self._veth = veth
        # brought up together with all other interfaces of the nodes
        self._is_up = True

    def down(self) -> None:
        self._veth.set_up(False)
        self._is_up = False

    def up(self) -> None:
        self._veth.set_up(True)
        self._is_up = True

    def is_up(self) -> bool:
        return self._is_up

    def is_down(self) -> bool:
        return not self._is_up

    def is_local(self) -> bool:
        """Whether this host emulates both ends of the link."""
        return True

    def fails_silently(self) -> bool:
        """Whether `down()` leaves the carrier of the nodes up, so kirad only notices
        the failure by missing messages, after tens of seconds.
        """
        return False

    def id(self, of: KIRANode) -> str | None:
        """Name of the link's interface in the node, None if it doesn't end there."""
        if of == self._nodes[0]:
            return self._veth.if_x
        if of == self._nodes[1]:
            return self._veth.if_y
        return None


class VxlanLink(KIRALink):
    """A link to a node on another host, over a VXLAN interface of the local node.

    Only the local end is set up or down. The other host keeps its end up, but no
    packet passes the link in either direction while the local end is down. The
    other host's view of the topology doesn't learn about the change.
    """

    def __init__(self, node: KIRANode, ifname: str, remote_host: str) -> None:
        self._node = node
        self._ifname = ifname
        self.remote_host = remote_host
        self._is_up = True

    def down(self) -> None:
        self._node.ip("link", "set", "dev", self._ifname, "down")
        self._is_up = False

    def up(self) -> None:
        self._node.ip("link", "set", "dev", self._ifname, "up")
        self._is_up = True

    def is_local(self) -> bool:
        return False

    def id(self, of: KIRANode) -> str | None:
        return self._ifname if of == self._node else None


class ForeignLink(KIRALink):
    """A link between two nodes emulated on other hosts.

    It is assumed to be up: the state is controlled on the other hosts.
    """

    def __init__(self, host_x: str, host_y: str) -> None:
        self.hosts = (host_x, host_y)
        self._is_up = True

    def down(self) -> None:
        raise RuntimeError(f"link between nodes on hosts {self.hosts} is not local")

    def up(self) -> None:
        raise RuntimeError(f"link between nodes on hosts {self.hosts} is not local")

    def is_local(self) -> bool:
        return False

    def id(self, of: KIRANode) -> str | None:
        _ = of
        return None
