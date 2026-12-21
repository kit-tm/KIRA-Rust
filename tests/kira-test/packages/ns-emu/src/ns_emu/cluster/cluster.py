"""Distribution of one emulated topology over several hosts.

Every host loads the same GML topology and the same cluster file and emulates only
the nodes assigned to it. Links between nodes on different hosts are VXLAN tunnels
between the hosts. All hosts derive the assignment of nodes and the VXLAN network
identifiers (VNIs) of the links from these two files alone, so they agree on them
without talking to each other.

A cluster file (TOML) looks like this::

    # underlay interface for the VXLAN tunnels (optional, default: routing decides)
    device = "eth0"
    # VNI of the first link between hosts (optional)
    vni_base = 1000
    # UDP port of VXLAN (optional)
    port = 4789
    # MTU of the VXLAN interfaces in the nodes (optional, default: the kernel's)
    mtu = 1450

    [hosts.alpha]
    address = "192.0.2.1"     # underlay address of the host

    [hosts.beta]
    address = "192.0.2.2"
    nodes = ["k7", "k8"]      # optional: nodes pinned to this host (see below)

A node is assigned to a host by its GML attribute `host`, otherwise by the `nodes`
list of a host (by label, or by a further name of the `aliases` given to
`Cluster.assign`), otherwise automatically. Every host gets an equal share of the nodes
(at most one node more than another host, unless pinned nodes demand more). The hosts
start from seeds far apart (or their pinned nodes) and grow their regions together,
each taking the free neighbor with the most links into its region. Then swaps of
nodes between hosts join pieces of regions and cut links between hosts, as long as
that keeps the sizes. The regions are connected if the topology allows that with
equal shares, which meshed topologies do, but not every tree.
"""

from __future__ import annotations

import logging
import subprocess
import tomllib
from collections.abc import Hashable
from dataclasses import dataclass, field
from ipaddress import ip_address
from pathlib import Path
from typing import TYPE_CHECKING, Any

import networkx as nx

from ns_emu.cluster.assignment import Aliases, assign_nodes
from ns_emu.cluster.cluster_error import ClusterError
from ns_emu.cluster.cluster_host import ClusterHost
from ns_emu.cluster.cross_link import CrossLink
from ns_emu.cluster.vnis import cross_host_edges, vxlan_ifname

if TYPE_CHECKING:
    from ns_emu.netns import Namespace

logger = logging.getLogger(__name__)

DEFAULT_VNI_BASE = 1000
DEFAULT_PORT = 4789
MAX_VNI = 2**24 - 1


@dataclass(frozen=True)
class Cluster:
    hosts: dict[str, ClusterHost]
    local: str
    device: str | None = None
    vni_base: int = DEFAULT_VNI_BASE
    port: int = DEFAULT_PORT
    mtu: int | None = None
    # node -> host, filled by `assign`
    assignment: dict[Hashable, str] = field(default_factory=dict, compare=False)

    @classmethod
    def load(cls, path: Path, local: str) -> Cluster:
        with path.open("rb") as f:
            raw = tomllib.load(f)
        return cls.from_dict(raw, local)

    @classmethod
    def from_dict(cls, raw: dict[str, Any], local: str) -> Cluster:
        raw_hosts = raw.get("hosts")
        if not isinstance(raw_hosts, dict) or not raw_hosts:
            raise ClusterError("the cluster file defines no [hosts.<name>] tables")

        hosts: dict[str, ClusterHost] = {}
        for name, raw_host in raw_hosts.items():
            try:
                address = ip_address(raw_host["address"])
            except (KeyError, TypeError, ValueError) as e:
                raise ClusterError(f"host {name}: invalid or missing address") from e
            nodes = tuple(str(n) for n in raw_host.get("nodes", ()))
            hosts[name] = ClusterHost(name, address, nodes)

        if local not in hosts:
            raise ClusterError(
                f"this host '{local}' is not in the cluster file"
                f" (hosts: {', '.join(hosts)}); select it with --host"
            )
        families = {h.address.version for h in hosts.values()}
        if len(families) > 1:
            raise ClusterError("all host addresses must be of the same IP version")

        cluster = cls(
            hosts=hosts,
            local=local,
            device=raw.get("device"),
            vni_base=int(raw.get("vni_base", DEFAULT_VNI_BASE)),
            port=int(raw.get("port", DEFAULT_PORT)),
            mtu=int(raw["mtu"]) if "mtu" in raw else None,
        )
        if not 0 < cluster.vni_base <= MAX_VNI:
            raise ClusterError(f"vni_base must be in 1..{MAX_VNI}")
        return cluster

    @property
    def local_host(self) -> ClusterHost:
        return self.hosts[self.local]

    def assign(
        self, graph: nx.Graph, aliases: Aliases | None = None
    ) -> dict[Hashable, str]:
        """Assigns each node of the graph to a host (see the module documentation).

        `aliases` are further names of a node the cluster file may pin it by.
        """
        self.assignment.clear()
        self.assignment.update(assign_nodes(graph, self.hosts, aliases))
        return self.assignment

    def host_of(self, tid: Hashable) -> str:
        return self.assignment[tid]

    def is_local(self, tid: Hashable) -> bool:
        return self.assignment[tid] == self.local

    def cross_links(self, graph: nx.Graph) -> list[CrossLink]:
        """The links of the graph between this host and others, with their VNIs."""
        links = []
        for vni, (x, y) in enumerate(cross_host_edges(graph, self.assignment)):
            vni += self.vni_base  # noqa: PLW2901
            if vni > MAX_VNI:
                raise ClusterError("too many links between hosts for vni_base")
            if self.is_local(x):
                local_tid, remote_tid = x, y
            elif self.is_local(y):
                local_tid, remote_tid = y, x
            else:
                continue
            remote_host = self.hosts[self.assignment[remote_tid]]
            links.append(CrossLink(local_tid, remote_tid, remote_host, vni))
        return links

    def create_vxlan(self, link: CrossLink, netns: Namespace) -> str:
        """Creates the VXLAN interface of the link in the namespace `netns`, up.

        The interface is created in the namespace of this process, so its UDP socket
        stays there and reaches the other host over the underlay, and then moved into
        `netns`. Returns the name of the interface.
        """
        ifname = vxlan_ifname(link.vni)
        # an interface left over by an aborted run would block the name
        subprocess.run(
            ["ip", "link", "del", ifname],
            check=False,
            capture_output=True,
        )
        cmd = [
            "ip", "link", "add", ifname, "type", "vxlan",
            "id", str(link.vni),
            "local", str(self.local_host.address),
            "remote", str(link.remote_host.address),
            "dstport", str(self.port),
            "nolearning",
        ]  # fmt: skip
        if self.device:
            cmd += ["dev", self.device]
        _run(cmd)
        _run(["ip", "link", "set", ifname, "netns", netns.id])
        # addresses are left to the software in the namespace
        if self.mtu is not None:
            netns.ip("link", "set", ifname, "mtu", str(self.mtu))
        netns.ip("link", "set", ifname, "up")
        return ifname

    def describe(self) -> str:
        counts = {name: 0 for name in self.hosts}
        for host in self.assignment.values():
            counts[host] += 1
        return ", ".join(
            f"{name}{'*' if name == self.local else ''}"
            f" ({self.hosts[name].address}): {counts[name]} nodes"
            for name in self.hosts
        )


def _run(cmd: list[str]) -> None:
    result = subprocess.run(cmd, check=False, capture_output=True, text=True)
    if result.returncode != 0:
        raise RuntimeError(f"'{' '.join(cmd)}' failed: {result.stderr.strip()}")
