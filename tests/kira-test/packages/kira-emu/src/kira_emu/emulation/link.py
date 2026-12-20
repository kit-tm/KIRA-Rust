from __future__ import annotations

import re

from kira_emu.emulation.node import KIRANode
from kira_emu.netns import Namespace, Veth

# nftables table in the namespaces of the nodes that drops the frames of silently
# failed links
_NFT_TABLE = "kiratest"


def _silent_chain(ifname: str) -> str:
    return "silent_" + re.sub(r"[^A-Za-z0-9_]", "_", ifname)


class KIRALink:
    """A link between two nodes emulated on this host, as a veth pair.

    With `silent`, `down()` keeps the carrier of both ends up and drops every frame
    arriving at them instead (nftables, `netdev` family, `ingress` hook), as when a
    switch or a medium in between fails: kirad notices it only by missing messages.
    Otherwise both ends go down and lose the carrier.
    """

    _is_up: bool
    # VxlanLink and ForeignLink always fail with the carrier
    silent: bool = False
    _dropping: bool = False

    def __init__(
        self, node_x: KIRANode, node_y: KIRANode, veth: Veth, silent: bool = False
    ) -> None:
        self._nodes = (node_x, node_y)
        self._veth = veth
        self.silent = silent
        # brought up together with all other interfaces of the nodes
        self._is_up = True
        # how the link was taken down, to repair it the same way
        self._dropping = False

    def down(self) -> None:
        if not self._is_up:
            return
        if self.silent:
            for ns, ifname in self._veth.ends():
                _drop_ingress(ns, ifname, True)
            self._dropping = True
        else:
            self._veth.set_up(False)
        self._is_up = False

    def up(self) -> None:
        if self._is_up:
            return
        if self._dropping:
            for ns, ifname in self._veth.ends():
                _drop_ingress(ns, ifname, False)
            self._dropping = False
        else:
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
        return self.silent

    def id(self, of: KIRANode) -> str | None:
        """Name of the link's interface in the node, None if it doesn't end there."""
        if of == self._nodes[0]:
            return self._veth.if_x
        if of == self._nodes[1]:
            return self._veth.if_y
        return None


def _drop_ingress(ns: Namespace, ifname: str, drop: bool) -> None:
    """Drops all frames arriving at the interface, or stops dropping them."""
    chain = _silent_chain(ifname)
    if drop:
        ns.run(
            "nft",
            "-f",
            "-",
            stdin=(
                f"table netdev {_NFT_TABLE} {{\n"
                f"  chain {chain} {{\n"
                f'    type filter hook ingress device "{ifname}" priority 0;'
                " policy drop;\n"
                "  }\n"
                "}\n"
            ),
        )
    else:
        ns.run("nft", "delete", "chain", "netdev", _NFT_TABLE, chain)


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
