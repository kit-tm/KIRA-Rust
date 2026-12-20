"""Emulated L2 switches and the links between nodes over them.

Every switch is a Linux bridge in its own network namespace. The ports are veth pairs
from a node to the bridge, the trunks veth pairs between two bridges. The topology as
kirad sees it (see `kira_emu.domain.segments`) has a `SegmentLink` between every two
ports of different members of a segment, and a `LinkBundle` between nodes connected
more than once.

Failures:

- `SwitchPort.down()`: the cable of a node is pulled; only that node sees the loss of
  the carrier, the other members of the segment don't.
- `KIRASwitch.down()`: the switch loses power, all its ports lose the carrier.
  `KIRASwitch.down(carrier=False)`: the switch stops forwarding, but the ports keep
  their carrier (a hung switch): the nodes only notice that the frames stop.
- `SwitchTrunk.down()`: the cable between two switches is pulled.
- `SegmentLink.down()`: only the frames between two ports are dropped (by nftables in
  the bridges), as if the two members couldn't hear each other while both keep their
  carrier. This is the failure of one edge of the topology kirad sees, so tests
  that fail links of the topology work on segments too. It is always silent
  (`silent` is ignored): the members keep the carrier for the others.
"""

from __future__ import annotations

import json
import logging
import select
import socket
import time
from collections.abc import Hashable
from dataclasses import dataclass
from functools import cached_property

from kira_emu.domain.segments import Port, Segment, SegmentPath
from kira_emu.emulation.link import KIRALink, drop_ingress
from kira_emu.emulation.node import KIRANode
from kira_emu.netns import Namespace, Veth

logger = logging.getLogger(__name__)

BRIDGE = "br0"
# nftables table in the namespace of every switch that drops frames between two ports
_NFT_TABLE = "kiratest"
_NFT_RULESET = f"""
table bridge {_NFT_TABLE} {{
    set blocked {{ type ifname . ether_addr; }}
    chain forward {{
        type filter hook forward priority 0; policy accept;
        oifname . ether saddr @blocked drop
    }}
}}
"""


class KIRASwitch:
    """An L2 switch: a Linux bridge in its own namespace."""

    def __init__(self, tid: Hashable, ns: Namespace) -> None:
        self.tid = tid
        self.ns = ns
        self.ports: dict[Port, SwitchPort] = {}
        self.trunks: list[SwitchTrunk] = []
        self._is_up = True
        self._powered = True
        self._nft_ready = False

    def __str__(self) -> str:
        return f"switch {self.tid}"

    def down(self, carrier: bool = True) -> None:
        """Stops forwarding. With `carrier`, all ports lose the carrier as well."""
        self.ns.ip("link", "set", "dev", BRIDGE, "down")
        if carrier:
            for port in self.ports.values():
                port.veth.set_up(False)
            for trunk in self.trunks:
                trunk.veth.set_up(False)
        self._is_up = False
        self._powered = not carrier

    def up(self) -> None:
        """Forwards again, and brings up the ports and trunks the switch took down
        (not those taken down on their own).
        """
        if not self._powered:
            for port in self.ports.values():
                if port.is_up() or port.hung():
                    port.veth.set_up(True)
            for trunk in self.trunks:
                if trunk.is_up():
                    trunk.veth.set_up(True)
        self.ns.ip("link", "set", "dev", BRIDGE, "up")
        self._is_up = True
        self._powered = True

    def is_up(self) -> bool:
        return self._is_up

    def powered(self) -> bool:
        """Whether the ports have carrier (unless taken down on their own)."""
        return self._powered

    def set_options(self, *options: str) -> None:
        """Changes options of the bridge, e.g. `mcast_querier 0`."""
        self.ns.ip("link", "set", "dev", BRIDGE, "type", "bridge", *options)

    def mdb(self) -> list[dict]:
        """The multicast groups the bridge learned by MLD snooping (`bridge mdb`)."""
        out = self.ns.run("bridge", "-j", "mdb", "show", "dev", BRIDGE).stdout
        entries = []
        for item in json.loads(out or "[]"):
            entries.extend(item.get("mdb", []))
        return entries

    def forget(self, port_ifname: str, group: str) -> None:
        """Removes the membership of the port in the multicast group the bridge
        learned (`bridge mdb del`), as if it had timed out.
        """
        self.ns.run(
            "bridge", "mdb", "del", "dev", BRIDGE, "port", port_ifname, "grp", group
        )

    def block(self, port_ifname: str, source_mac: str, blocked: bool) -> None:
        """Drops (or forwards again) the frames from `source_mac` out of the port."""
        if not self._nft_ready:
            self.ns.run("nft", "-f", "-", stdin=_NFT_RULESET)
            self._nft_ready = True
        action = "add" if blocked else "delete"
        self.ns.run(
            "nft",
            action,
            "element",
            "bridge",
            _NFT_TABLE,
            "blocked",
            f"{{ {port_ifname} . {source_mac} }}",
        )


class SwitchPort:
    """The cable of a node to a switch: a veth pair from the node to the bridge."""

    def __init__(
        self, port: Port, node: KIRANode, switch: KIRASwitch, veth: Veth
    ) -> None:
        self.port = port
        self.node = node
        self.switch = switch
        self.veth = veth
        self._is_up = True
        self._silent = False

    def __str__(self) -> str:
        return f"port {self.node_ifname} of {self.node} at {self.switch}"

    @property
    def node_ifname(self) -> str:
        return self.veth.if_x

    @property
    def bridge_ifname(self) -> str:
        return self.veth.if_y

    @cached_property
    def mac(self) -> str:
        """The MAC address of the node's interface."""
        out = self.node.ip("-j", "link", "show", "dev", self.node_ifname).stdout
        return json.loads(out)[0]["address"]

    def down(self, silent: bool = False) -> None:
        """Pulls the cable, or with `silent` lets the port hang: it drops all frames
        in both directions while the carrier stays.
        """
        if not self._is_up:
            return
        if silent:
            for ns, ifname in self.veth.ends():
                drop_ingress(ns, ifname, True)
        else:
            self.veth.set_up(False)
        self._silent = silent
        self._is_up = False

    def up(self) -> None:
        if self._is_up:
            return
        if self._silent:
            for ns, ifname in self.veth.ends():
                drop_ingress(ns, ifname, False)
        # a switch without power keeps the cable dark
        elif self.switch.powered():
            self.veth.set_up(True)
        self._is_up = True

    def is_up(self) -> bool:
        return self._is_up

    def hung(self) -> bool:
        return not self._is_up and self._silent


class SwitchTrunk:
    """The cable between two switches: a veth pair between the bridges."""

    def __init__(self, x: KIRASwitch, y: KIRASwitch, veth: Veth) -> None:
        self.switches = (x, y)
        self.veth = veth
        self._is_up = True

    def down(self) -> None:
        self.veth.set_up(False)
        self._is_up = False

    def up(self) -> None:
        if all(s.powered() for s in self.switches):
            self.veth.set_up(True)
        self._is_up = True

    def is_up(self) -> bool:
        return self._is_up


class EmulatedSegment:
    """The switches, ports and trunks of a segment."""

    def __init__(self, segment: Segment) -> None:
        self.segment = segment
        self.switches: dict[Hashable, KIRASwitch] = {}
        self.ports: dict[Port, SwitchPort] = {}
        self.trunks: dict[frozenset, SwitchTrunk] = {}

    def connected(self, a: Port, b: Port) -> bool:
        """Whether frames pass from port a to port b (ignoring blocked pairs)."""
        if not (self.ports[a].is_up() and self.ports[b].is_up()):
            return False
        path = self.segment.switch_path(a, b)
        if not all(self.switches[s].is_up() for s in path):
            return False
        return all(
            self.trunks[frozenset(hop)].is_up()
            for hop in zip(path, path[1:], strict=False)
        )


class SegmentLink(KIRALink):
    """The way between the ports of two members of a segment (see the module)."""

    def __init__(self, segment: EmulatedSegment, path: SegmentPath) -> None:
        self.segment = segment
        self.path = path
        self._ports = tuple(segment.ports[p] for p in path.ports)
        self._nodes = (self._ports[0].node, self._ports[1].node)
        self._is_up = True  # not blocked

    def __str__(self) -> str:
        a, b = self._ports
        return f"{a.node}/{a.node_ifname} - {b.node}/{b.node_ifname}"

    def _block(self, blocked: bool) -> None:
        a, b = self._ports
        b.switch.block(b.bridge_ifname, a.mac, blocked)
        a.switch.block(a.bridge_ifname, b.mac, blocked)

    def down(self, silent: bool = True) -> None:
        if self._is_up:
            self._block(True)
        self._is_up = False

    def up(self) -> None:
        if not self._is_up:
            self._block(False)
        self._is_up = True

    def is_up(self) -> bool:
        return self._is_up and self.segment.connected(*self.path.ports)

    def fails_silently(self) -> bool:
        return True

    def id(self, of: KIRANode) -> str | None:
        for port in self._ports:
            if port.node == of:
                return port.node_ifname
        return None


class LinkBundle(KIRALink):
    """Several links between two nodes, up while one of them is up.

    `down()` and `up()` act on all of them, `down(silent=True)` fails them silently
    (see KIRALink).
    """

    def __init__(self, links: list[KIRALink]) -> None:
        self.links = links
        self._is_up = True

    def __str__(self) -> str:
        return f"bundle of {len(self.links)} links"

    def down(self, silent: bool = False) -> None:
        for link in self.links:
            link.down(silent)

    def up(self) -> None:
        for link in self.links:
            link.up()

    def is_up(self) -> bool:
        return any(link.is_up() for link in self.links)

    def is_local(self) -> bool:
        return all(link.is_local() for link in self.links)

    def fails_silently(self) -> bool:
        return any(link.fails_silently() for link in self.links)

    def id(self, of: KIRANode) -> str | None:
        """The interface of the first link up, of the first one if none is up."""
        ups = [link for link in self.links if link.is_up()] or self.links
        return ups[0].id(of)


_ETH_P_ALL = 0x0003


@dataclass(frozen=True)
class Frame:
    """An Ethernet frame received on an interface."""

    dst: str
    src: str
    ethertype: int
    payload: bytes

    @property
    def is_multicast(self) -> bool:
        return int(self.dst.split(":")[0], 16) & 1 == 1


def _mac(raw: bytes) -> str:
    return ":".join(f"{b:02x}" for b in raw)


def capture(ns: Namespace, ifname: str, duration: float) -> list[Frame]:
    """The frames arriving at the interface in the namespace for `duration` seconds.

    With a packet socket, so it needs no tcpdump; outgoing frames are left out.
    """
    with ns.entered():
        sock = socket.socket(
            socket.AF_PACKET, socket.SOCK_RAW, socket.htons(_ETH_P_ALL)
        )
    frames = []
    try:
        sock.bind((ifname, 0))
        deadline = time.monotonic() + duration
        while (left := deadline - time.monotonic()) > 0:
            ready, _, _ = select.select([sock], [], [], left)
            if not ready:
                continue
            data, address = sock.recvfrom(65535)
            if address[2] == socket.PACKET_OUTGOING:
                continue
            frames.append(
                Frame(
                    _mac(data[0:6]),
                    _mac(data[6:12]),
                    int.from_bytes(data[12:14]),
                    data[14:],
                )
            )
    finally:
        sock.close()
    return frames
