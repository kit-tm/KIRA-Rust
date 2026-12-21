from __future__ import annotations

import json
import logging
import re
import shutil
from functools import cache, singledispatchmethod
from ipaddress import (
    AddressValueError,
    IPv6Address,
    IPv6Network,
)
from subprocess import PIPE
from typing import TYPE_CHECKING

from kira_common.domain import (
    KiraIP,
    NodeIP,
    PathIP,
    forwarding_mode,
    get_ip_prefixes,
)

from kira_emu.node.srv6_path_table import Srv6PathTable

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode

logger = logging.getLogger(__name__)


@cache
def require_nft() -> None:
    """Raises if `nft` is missing, which is needed to read the nodes' PathID tables."""
    # without it every lookup fails and would be mistaken for a missing entry
    if shutil.which("nft") is None:
        raise RuntimeError(
            "nft (nftables) not found in PATH: it is required to inspect the "
            "PathID forwarding tables of the nodes"
        )


# A packet is encapsulated at most once per path segment.
MAX_ENCAP_LABELS = 2


class Forwarding:
    """How a node forwards packets, read from its routes, nftables and eBPF maps."""

    def __init__(self, node: KIRANode) -> None:
        self.node = node
        self.srv6_path_table = Srv6PathTable(node)

    @singledispatchmethod
    def next_ip(self, ip: KiraIP) -> KiraIP | None:
        """
        Returns next KiraIP used for forwarding of the packet.
        Usually this IP changes per hop but can remain the same,
        if the packet is not encapsulated but forwarded unchanged to the next hop.
        """
        _ = ip
        raise NotImplementedError("next_ip only implemented for NodeIP or PathIP")

    @next_ip.register
    def next_ip_encap(self, ip: PathIP) -> KiraIP | None:
        """Determines the next KiraIP of an encapsulated packet (with PathIP)."""

        if forwarding_mode() == "srv6":
            return self.srv6_path_table.next_ip(ip)

        # lookup nftables forwardmap for translation
        require_nft()
        cmd = f"nft get element ip6 kira forwardmap {{ {ip} }}"
        p = self.node.exec(cmd, logfile=PIPE)
        stdout, stderr = p.communicate()
        if p.returncode != 0:
            # usually the element doesn't exist
            error = stderr.decode("utf-8").strip()
            logger.debug(f"{ip} unknown to node {self.node}: {error}")
            return None
        stdout = stdout.decode("utf-8")

        # parse output
        match = re.search(r"elements = { [a-fA-F0-9:]+ : ([a-fA-F0-9:]+) }", stdout)
        if match:
            next_ip = IPv6Address(match.group(1))
            # label swap or decap
            if next_ip in get_ip_prefixes().path_ip:
                return PathIP(next_ip)
            if next_ip in get_ip_prefixes().node_ip:
                return NodeIP(next_ip)

        logger.error(
            f"{ip} unknown to node {self.node}: Parsing of output failed: {stdout}"
        )
        return None

    @next_ip.register
    def next_ip_decap(self, ip: NodeIP) -> KiraIP | None:
        """
        Determines the next KiraIP of an decapsulated packet (without PathIP).
        """

        # lookup ip route
        cmd = f"ip -6 -j route get {ip}"
        p = self.node.exec(cmd, logfile=PIPE)
        stdout, _ = p.communicate()
        if p.returncode != 0:
            return None
        stdout = stdout.decode("utf-8")

        # parse output
        result = json.loads(stdout)
        assert len(result) == 1
        result = result[0]

        # OPTION 1: ENCAP
        if "encap" in result:
            try:
                path_ip = IPv6Address(result["encap"]["dst"])
            except TypeError as e:
                # See https://git.kernel.org/pub/scm/network/iproute2/iproute2.git/commit/?id=0f32ef97babcbe77140a69218917937e6a50fb6c
                raise RuntimeError(
                    "iproute2 version >= 6.9.0 required for JSON output fix"
                ) from e
            assert path_ip in get_ip_prefixes().path_ip
            return PathIP(path_ip)

        # OPTION 2: it's us
        if result.get("type") == "local":
            # IP technically doesn't change
            return ip

        # OPTION 3: physical neighbor
        if "dst" in result and ip in IPv6Network(result["dst"]):
            return ip

        logger.error(f"Unexpected route for {ip} on node {self.node}: {result}")
        return None

    def encap_labels(self, ip: KiraIP) -> list[PathIP] | None:
        """
        Returns the PathIPs the node encapsulates a packet destined to `ip` with,
        the outermost one (used for forwarding to the next hop) first.

        Paths to contacts are split into up to two path segments, each with its own
        PathIP. The list is empty if the packet is not encapsulated and None on errors.
        """

        labels: list[PathIP] = []
        # nested encapsulation: the encapsulated packet may be encapsulated once more
        for _ in range(MAX_ENCAP_LABELS + 1):
            cmd = f"ip -6 -j route get {ip}"
            p = self.node.exec(cmd, logfile=PIPE)
            stdout, _ = p.communicate()
            if p.returncode != 0:
                return None
            result = json.loads(stdout.decode("utf-8"))
            assert len(result) == 1
            result = result[0]

            encap = result.get("encap")
            if encap is None:
                return labels
            if isinstance(encap, dict) and encap.get("encap_type") == "seg6":
                # SRv6: all segments at once, in the order they are traveled
                assert not labels
                return [PathIP(IPv6Address(seg)) for seg in encap["segs"]]
            try:
                # GRE: one PathIP per encapsulation
                path_ip = IPv6Address(encap["dst"])
            except TypeError as e:
                # See https://git.kernel.org/pub/scm/network/iproute2/iproute2.git/commit/?id=0f32ef97babcbe77140a69218917937e6a50fb6c
                raise RuntimeError(
                    "iproute2 version >= 6.9.0 required for JSON output fix"
                ) from e
            assert path_ip in get_ip_prefixes().path_ip
            ip = PathIP(path_ip)
            labels.insert(0, ip)

        logger.error(f"Too many nested encapsulations on node {self.node}: {labels}")
        return None

    # TODO: reduce complexity
    def next_hop(self, ip: KiraIP) -> NodeIP | None:  # noqa: PLR0911,PLR0912 -- ignore complexity warnings
        """
        Returns NodeIP of the next hop the packet will be forwarded to.

        The supplied IP is the egress IP of the packet after it has
        been processed by the node (relabeling, encapsulation, ...).
        To determine the egress IP use `self.next_ip`.
        """

        # lookup ip route
        cmd = f"ip -6 -j route get {ip}"
        p = self.node.exec(cmd, logfile=PIPE)
        stdout, _ = p.communicate()
        if p.returncode != 0:
            return None
        stdout = stdout.decode("utf-8")

        # parse output
        result = json.loads(stdout)
        assert len(result) == 1
        result = result[0]

        # OPTION 1: it's us
        if result.get("type") == "local":
            assert IPv6Address(result["prefsrc"]) == ip
            assert ip in get_ip_prefixes().node_ip
            return NodeIP(ip)

        # OPTION 2: Forward VIA next hop
        elif "gateway" in result:  # gateway == via :/
            gateway = IPv6Address(result["gateway"])
            if gateway in get_ip_prefixes().node_ip:
                return NodeIP(gateway)

            # in newer implementation we use LL-IPv6 as gateway
            assert gateway.is_link_local
            if self.node.link_local_owner is not None:
                return self.node.link_local_owner(gateway)
            dev = result.get("dev")

            cmd = "ip -6 -j route show"
            p = self.node.exec(cmd, logfile=PIPE)
            stdout, _ = p.communicate()
            if p.returncode != 0:
                logger.error(f"{ip} unknown to node {self.node}")
                return None
            # parse output
            stdout = stdout.decode("utf-8")
            routes = json.loads(stdout)

            # find NODE_IP dev <dev> entry to obtain NODE_IP
            next_hop = None
            for route in routes:
                # routes of underlay neighbors, not the encapsulating ones of contacts
                if (
                    route.get("dev") == dev
                    and route.get("protocol") == "static"
                    and "encap" not in route
                ):
                    dst = route.get("dst")
                    try:
                        dst = IPv6Address(dst)
                    except AddressValueError:
                        continue

                    if dst in get_ip_prefixes().node_ip:
                        # one node is reachable per interface without switches,
                        # see link_local_owner
                        if next_hop is not None:
                            raise NotImplementedError(
                                "Finding next hop in switched networks needs"
                                " link_local_owner"
                            )
                        next_hop = NodeIP(dst)
            return next_hop

        # OPTION 3: Overlay Hop -- (re)encapsulation on this node required
        elif "encap" in result:
            assert ip in get_ip_prefixes().node_ip

            # determine own ip
            if "prefsrc" in result:
                node_ip = IPv6Address(result["prefsrc"])
                assert node_ip in get_ip_prefixes().node_ip
                return NodeIP(node_ip)

            return self.node.node_id.to_node_ip()

        # OPTION 4: Physical neighbor
        elif "dst" in result and IPv6Address(result["dst"]) == ip:
            assert ip in get_ip_prefixes().node_ip
            return NodeIP(ip)

        logger.error(f"Unexpected route for {ip} on node {self.node}: {result}")
        return None
