import atexit
import contextlib
import json
import logging
import os
import pathlib
import signal
import time
import uuid
from functools import cached_property
from ipaddress import IPv4Network, IPv6Address
from subprocess import Popen, TimeoutExpired
from typing import ClassVar, Self

import networkx
from kira_common.domain import (
    ENV_KEY_IP_PREFIX,
    ENV_NO_KEY_ROUTING,
    ENV_NODE_IP_PREFIX,
    ENV_PATH_IP_PREFIX,
    IPPrefixes,
    KiraIP,
    NodeIP,
    Path,
    PathIP,
    env_flag,
    get_ip_prefixes,
    set_ip_prefixes,
)
from networkx import Graph
from ns_emu import netns
from ns_emu.netns import Namespace, Veth, valid_ifname
from ns_emu.network import (
    BRIDGE,
    Cable,
    EmulatedSegment,
    ForeignCable,
    Switch,
    SwitchPort,
    Trunk,
    VethCable,
    VxlanCable,
)
from ns_emu.topology import TopologyError, bridge_options

from kira_emu import requirements
from kira_emu.domain.segments import SegmentPath
from kira_emu.domain.topology import KIRATopology
from kira_emu.emulation.cluster import Cluster
from kira_emu.emulation.link import KIRALink
from kira_emu.emulation.node import KIRANode
from kira_emu.emulation.switch import LinkBundle, SegmentLink

logger = logging.getLogger(__name__)

# the nodes forward packets for each other
FORWARDING_SYSCTLS = {
    "net.ipv6.conf.all.forwarding": 1,
    "net.ipv4.ip_forward": 1,
}

# bridge in the namespace of the OTel switch
OTEL_BRIDGE = "otelbr"


class KIRATest[T]:  # T = topology id type, usually int or str
    """
    KIRA Test
    =========

    Emulates a topology with a network namespace per node and veth pairs as links,
    and runs kirad in every node.

    The KIRATest has access to the theoretical topology and therefore
    can test the theoretical view with the one experienced by a KIRANode.

    Parameters
    ----------
    config : Graph or path to GML file
        The configuration for the test.
    ip_prefixes : IPPrefixes, optional
        Prefixes of NodeIPs and PathIPs used by all nodes.
        Defaults to the prefixes from the environment variables also used by kirad.
    cluster : Cluster, optional
        Emulate only the nodes assigned to this host of the cluster and connect them
        to nodes on other hosts over VXLAN (see `kira_emu.emulation.cluster`).
    start_interval : float, optional
        Start the daemons staggered: wait this many seconds after each `start_batch`
        daemons, so not all nodes contend for the CPU while they come up.
    start_batch : int, optional
        Number of daemons started at once with `start_interval` (default: 1).
    dht_binary : path to kira-dht, optional
        The DHT module started next to kirad on every node.
        Without it, the nodes have no DHT.
    dns_binary : path to kira-dns, optional
        The DNS resolver started next to kira-dht on every node, resolving the names
        of the nodes (`<name>.kira.internal`) at `[::1]:53`. Needs `dht_binary`.

    The daemons and namespaces exist until `close()` (also on leaving a `with` block).
    Tests that are still running at interpreter exit are closed then.
    """

    # tests whose daemons may still run
    _running: ClassVar[list["KIRATest"]] = []

    def __init__(  # noqa: PLR0912, PLR0915
        self,
        config: Graph | pathlib.Path,
        kirad_binary: pathlib.Path = pathlib.Path("./target/debug/kirad"),
        perf: set[T] | None = None,
        otel_ip: IPv4Network | None = None,
        ip_prefixes: IPPrefixes | None = None,
        *,
        cluster: Cluster | None = None,
        start_interval: float | None = None,
        start_batch: int | None = None,
        kellyd_binary: pathlib.Path | None = None,
        key_routing: bool | None = None,
        dht_binary: pathlib.Path | None = None,
        dns_binary: pathlib.Path | None = None,
    ) -> None:
        self._otel_ip = otel_ip or IPv4Network("10.42.0.0/24")

        # the checks derive NodeIPs and PathIPs with the same prefixes as the nodes
        if ip_prefixes is not None:
            set_ip_prefixes(ip_prefixes)
        self.ip_prefixes = get_ip_prefixes()
        logger.info(
            f"Using NodeIP prefix {self.ip_prefixes.node_ip}"
            f" and PathIP prefix {self.ip_prefixes.path_ip}"
        )

        if isinstance(config, pathlib.Path):
            # Load the configuration from the GML file
            graph = networkx.readwrite.read_gml(config)
            self.topology = KIRATopology(graph)
        else:
            self.topology = KIRATopology(config)

        self.cluster = cluster
        if cluster is not None and self.topology.physical is not self.topology.topology:
            raise TopologyError(
                "switches and parallel links aren't supported in a cluster"
            )
        if cluster is not None:
            cluster.assign(self.topology.topology)
            logger.info(f"Cluster hosts: {cluster.describe()}")

        self.kirad_binary = kirad_binary
        if dns_binary is not None and dht_binary is None:
            raise ValueError("kira-dns needs kira-dht: pass dht_binary as well")
        self.dht_binary = dht_binary
        self.dns_binary = dns_binary
        self.processes: list[Popen] = []
        # arguments and wrapper of each node's kirad to start it again
        self._daemons: dict = {}
        KIRATest._running.append(self)
        self._otel_ips = iter(self._otel_ip.hosts())
        next(self._otel_ips)  # skip IP for host

        logger.info("Setting up the topology ...")
        # namespaces of concurrent tests and of aborted runs must not collide
        self._ns_prefix = f"kira-{uuid.uuid4().hex[:8]}"
        local_tids = [
            tid
            for tid, _ in self.topology.configs()
            if cluster is None or cluster.is_local(tid)
        ]
        # numbers of the nodes, for interface names when the tids don't fit
        index = {tid: i for i, tid in enumerate(local_tids)}
        nodes = []
        for tid, cfg in self.topology.configs():
            if tid not in index:
                continue
            node = KIRANode(cfg, f"{self._ns_prefix}-{index[tid]}")
            self.topology.nodes[tid] = node
            nodes.append(node)
        # deleted on close() from here on, also if the setup fails
        self._namespaces: list[Namespace] = list(nodes)
        netns.create(nodes)
        for node in nodes:
            node.set_sysctls(FORWARDING_SYSCTLS)

        logger.info("Setting up interfaces ...")

        logger.debug("Collecting interfaces ...")
        interfaces: dict[Namespace, list[str]] = {node: [] for node in nodes}
        # the physical links by their edge (x, y, key) of the GML graph
        self.cables: dict[tuple[T, T, int], Cable] = {}
        switch_interfaces, veths = self._setup_switches(interfaces)
        for x, y, phy_links in self.topology.physical_links:
            if x not in index or y not in index:
                continue  # see _setup_cluster_links
            nx = self.topology.nodes[x]
            ny = self.topology.nodes[y]
            links: list[KIRALink] = []
            for spec in phy_links:
                if isinstance(spec, SegmentPath):
                    segment = self.segments[spec.segment]
                    links.append(SegmentLink(segment, spec))
                    continue

                # unique in the node: one link to each neighbor, numbered if more
                suffix = f"_{spec.key}" if spec.key else ""
                if_x, if_y = f"n{x}n{y}{suffix}", f"n{y}n{x}{suffix}"
                if not (valid_ifname(if_x) and valid_ifname(if_y)):
                    if_x, if_y = f"i{index[y]}{suffix}", f"i{index[x]}{suffix}"
                veth = Veth(nx, if_x, ny, if_y)
                veths.append(veth)
                interfaces[nx].append(if_x)
                interfaces[ny].append(if_y)
                cable = VethCable(veth)
                self.cables[x, y, spec.key] = cable
                links.append(KIRALink(nx, ny, cable))
            self.topology.links[x, y] = (
                links[0] if len(links) == 1 else LinkBundle(links)
            )

        # an entry for every neighbor and the multicast group on each interface
        logger.debug("Checking network requirements ...")
        neighbor_entries = sum(
            len(links) for _, _, links in self.topology.physical_links
        )
        for problem in requirements.neighbor_limits(len(nodes), 2 * neighbor_entries):
            logger.warning(problem)

        # 2.) Create actual links in a single batch
        logger.debug("Creating interfaces ...")
        netns.connect(veths)
        # the ports don't take part in IPv6, unlike the bridge, which sends the MLD
        # queries as querier
        for switch in self.switches.values():
            netns.ip_batch(
                (
                    f"link set dev {ifname} addrgenmode none master {BRIDGE}"
                    for ifname in switch_interfaces[switch.ns]
                    if ifname != BRIDGE
                ),
                switch.ns,
            )

        # kirad gets its link-local addresses with the links and assigns its NodeIP
        # itself; DAD is left at the kernel default
        logger.debug("Up interfaces ...")
        netns.bring_up(interfaces | switch_interfaces)
        if self.switches:
            # behind a switch, the route doesn't tell which neighbor is the next hop
            self._link_local_owners: dict[IPv6Address, KIRANode] = {}
            for node in nodes:
                node.link_local_owner = self._link_local_owner
        if cluster is not None:
            self._setup_cluster_links(cluster)

        # all links ready as on a booted host; kirad before 2026-11-27 panicked when
        # it started before IPv6 was configured on any link (multicast join)
        not_ready = netns.wait_ipv6_ready(interfaces)
        if not_ready:
            logger.warning(
                f"IPv6 not configured on {len(not_ready)} interfaces:"
                f" {', '.join(not_ready[:10])}"
            )

        # key-based routing: as in the environment of kirad (KIRA_NO_KEY_ROUTING) unless
        # given, always with kellyd, whose queries to KeyIPs pass all nodes
        if key_routing is None:
            key_routing = not env_flag(ENV_NO_KEY_ROUTING)
        if kellyd_binary is not None and not key_routing:
            logger.warning("kellyd needs key-based routing: enabling it on all nodes")
            key_routing = True
        self.key_routing = key_routing
        for node in self.topology.nodes:
            node.key_routing = key_routing

        logger.info("Starting daemons ...")
        if start_batch is not None and start_batch < 1:
            raise ValueError("start_batch must be at least 1")
        started = 0
        for tid, cfg in self.topology.configs():
            node = self.topology.nodes.get(tid)
            if node is None:
                continue  # emulated on another host
            if start_interval and started and started % (start_batch or 1) == 0:
                time.sleep(start_interval)
            started += 1
            args: list[str] = []

            # kirad inherits the environment, so arguments must override set variables
            if not self.ip_prefixes.is_default() or any(
                env in os.environ
                for env in (ENV_NODE_IP_PREFIX, ENV_PATH_IP_PREFIX, ENV_KEY_IP_PREFIX)
            ):
                args.extend(self.ip_prefixes.kirad_args())

            if cfg.otel:
                args.append("--open-telemetry")
                self.setup_otel(node)

            if perf and tid in perf:
                wrapper = (
                    "perf record -F 997 --call-graph dwarf,64000 "
                    f"-g -o log/perf-{node}.data"
                )
            else:
                wrapper = None
            kira_process = node.start(kirad_binary, *args, wrapper=wrapper)
            self.processes.append(kira_process)
            self._daemons[tid] = (args, wrapper)

        if kellyd_binary is not None:
            logger.info("Starting kellyd ...")
            for node in self.topology.nodes:
                # kellyd waits for kirad
                self.processes.append(node.start_kellyd(kellyd_binary))

        # after kirad, so the DHT modules find it without waiting for a retry
        if dht_binary is not None:
            logger.info("Starting DHT modules ...")
            for node in self.topology.nodes:
                self.processes.append(node.start_dht(dht_binary))

        # after kira-dht, which it stores the names in
        if dns_binary is not None:
            logger.info("Starting DNS resolvers ...")
            for node in self.topology.nodes:
                self.processes.append(node.start_dns(dns_binary))

    def _setup_switches(
        self,
        interfaces: dict[Namespace, list[str]],
    ) -> tuple[dict[Namespace, list[str]], list[Veth]]:
        """Creates the bridges of the switches in their namespaces, and adds the veth
        pairs of their ports and trunks to `veths` and the ports' ends in the nodes to
        `interfaces`.

        Returns the interfaces to bring up in the namespaces of the switches
        and a list of all veth pairs to connect.
        """

        self.switches: dict[T, Switch] = {}
        self.segments: dict[str, EmulatedSegment] = {}
        physical = self.topology.physical

        logger.debug("Collecting switches ...")
        for segment in self.topology.segments.values():
            emulated = EmulatedSegment(segment)
            self.segments[segment.name] = emulated
            for tid in segment.switches:
                ns = Namespace(f"{self._ns_prefix}-s{len(self.switches)}")
                switch = Switch(tid, ns)
                self.switches[tid] = switch
                emulated.switches[tid] = switch
        if not self.switches:
            return {}, []

        logger.info("Creating switches ...")
        namespaces = [switch.ns for switch in self.switches.values()]
        self._namespaces.extend(namespaces)
        netns.create(namespaces)
        switch_interfaces: dict[Namespace, list[str]] = {}
        for switch in self.switches.values():
            options = " ".join(bridge_options(physical.nodes[switch.tid]))
            netns.ip_batch([f"link add {BRIDGE} type bridge {options}"], switch.ns)
            switch_interfaces[switch.ns] = [BRIDGE]

        def bridge_ifname(switch: Switch, prefix: str) -> str:
            # ports and trunks numbered in the bridge's namespace
            ifname = f"{prefix}{len(switch_interfaces[switch.ns])}"
            switch_interfaces[switch.ns].append(ifname)
            return ifname

        logger.debug("Creating switch ports and trunks...")
        veths: list[Veth] = []
        for i, emulated in enumerate(self.segments.values()):
            segment = emulated.segment
            for j, port in enumerate(segment.ports):
                node = self.topology.nodes[port.node]
                switch = self.switches[port.switch]

                suffix = f"_{port.key}" if port.key else ""
                node_if = f"n{port.node}n{port.switch}{suffix}"
                if not valid_ifname(node_if):
                    node_if = f"s{i}p{j}"

                veth = Veth(node, node_if, switch.ns, bridge_ifname(switch, "p"))
                veths.append(veth)
                interfaces[node].append(node_if)
                sp = SwitchPort(port, node, switch, veth)
                switch.ports[port] = sp
                emulated.ports[port] = sp
                self.cables[port.node, port.switch, port.key] = sp
            for trunk_edge in segment.trunks:
                x, y, key = trunk_edge.x, trunk_edge.y, trunk_edge.key
                sx, sy = self.switches[x], self.switches[y]
                veth = Veth(
                    sx.ns, bridge_ifname(sx, "t"), sy.ns, bridge_ifname(sy, "t")
                )
                veths.append(veth)
                trunk = Trunk(sx, sy, veth)
                self.cables[x, y, key] = trunk
                sx.trunks.append(trunk)
                sy.trunks.append(trunk)
                emulated.trunks[frozenset((x, y))] = trunk
        return switch_interfaces, veths

    def _link_local_owner(self, address: IPv6Address) -> NodeIP | None:
        """The NodeIP of the node with the link-local address on an interface."""
        if address not in self._link_local_owners:
            for node in self.topology.nodes:
                out = node.ip("-j", "-6", "address", "show", "scope", "link").stdout
                for interface in json.loads(out or "[]"):
                    for info in interface.get("addr_info", []):
                        if "local" in info:
                            address = IPv6Address(info["local"])
                            self._link_local_owners[address] = node
        owner = self._link_local_owners.get(address)
        return None if owner is None else owner.node_id.to_node_ip()

    def cable(self, x: T, y: T, key: int = 0) -> Cable | None:
        """The physical link between x and y (the `key`th of parallel ones), nodes
        or switches, None if there is none.
        """
        for edge in ((x, y, key), (y, x, key)):
            if edge in self.cables:
                return self.cables[edge]
        return None

    def cables_of(self, x: T) -> list[tuple[T, int, Cable]]:
        """The physical links of the node or switch x: the other end, key, link."""
        return [
            (b if a == x else a, key, cable)
            for (a, b, key), cable in self.cables.items()
            if x in (a, b)
        ]

    def blocked_links(self) -> list[SegmentLink]:
        """The ways through segments whose switches drop frames between the members
        (see `SegmentLink.block`).
        """
        links = []
        for _, _, link in self.topology.links:
            parts = link.links if isinstance(link, LinkBundle) else [link]
            links += [p for p in parts if isinstance(p, SegmentLink) and p.blocked()]
        return links

    def switch_port(self, node: T, switch: T, key: int = 0) -> SwitchPort:
        """The port of the node at the switch (the `key`th if there are more)."""
        return next(
            port
            for port in self.switches[switch].ports.values()
            if port.port.node == node and port.port.key == key
        )

    def _setup_cluster_links(self, cluster: Cluster) -> None:
        """Sets up the links to nodes on other hosts and between them."""
        graph = self.topology.topology
        cross_links = cluster.cross_links(graph)
        logger.info(f"Setting up {len(cross_links)} VXLAN links to other hosts ...")
        for link in cross_links:
            node = self.topology.nodes[link.local_tid]
            ifname = cluster.create_vxlan(link, node)
            vxlan = VxlanCable(node, ifname, link.remote_host.name)
            self.topology.links[link.local_tid, link.remote_tid] = KIRALink(
                node, None, vxlan
            )
            self.cables[link.local_tid, link.remote_tid, 0] = vxlan

        # the theoretical view of the vicinities needs the links beyond this host
        for x, y in graph.edges():
            if not (cluster.is_local(x) or cluster.is_local(y)):
                foreign = ForeignCable(cluster.host_of(x), cluster.host_of(y))
                self.topology.links[x, y] = KIRALink(None, None, foreign)
                self.cables[x, y, 0] = foreign

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()

    def close(self, timeout: float = 10.0) -> bool:
        """Stops the daemons of all nodes (see `stop_all_daemons`) and deletes the
        namespaces of the test.

        Namespaces of finished tests would pile up during a test session, together
        with their interfaces, routes and eBPF programs, and slow down the host until
        nodes don't come up in time. Can be called more than once.
        """
        stopped = self.stop_all_daemons(timeout)
        self._delete_namespaces()
        with contextlib.suppress(ValueError):
            KIRATest._running.remove(self)
        return stopped

    def _delete_namespaces(self) -> None:
        """Deletes the namespaces of the nodes and of the OTel switch, if created."""
        namespaces = list(getattr(self, "_namespaces", []))
        if "_otel_node" in self.__dict__:
            namespaces.append(self._otel_node)
        netns.delete(namespaces)
        if "_otel_node" in self.__dict__:
            # the host end of the OTel veth went with its peer in the switch
            del self.__dict__["_otel_node"]

    def stop_all_daemons(self, timeout: float = 10.0) -> bool:
        """Stops kirad, kellyd, kira-dht and kira-dns of all nodes, killing those still
        running then.

        All daemons are signalled at once, so the time doesn't grow with the network.
        Returns if no kirad is running anymore.
        """
        for node in self.topology.nodes:
            node.dht.close()
            node.kirad.close()
        # one scan of the processes for all nodes
        in_netns = netns.pids(self.topology.nodes)
        pids = [
            pid
            for node in self.topology.nodes
            for pid in (
                *node.select_dns(in_netns[node.id]),
                *node.select_dht(in_netns[node.id]),
                *node.select_kellyd(in_netns[node.id]),
                *node.select_kirad(in_netns[node.id]),
            )
        ]
        for sig in (signal.SIGTERM, signal.SIGKILL):
            for pid in pids:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, sig)
            deadline = time.monotonic() + timeout
            while (pids := [p for p in pids if _is_running(p)]) and (
                time.monotonic() < deadline
            ):
                time.sleep(0.1)
            if not pids:
                break
            logger.warning(f"{len(pids)} daemons did not stop on {sig.name}")

        # reap the shells that started the daemons
        for p in self.processes:
            with contextlib.suppress(TimeoutExpired):
                p.wait(timeout=1)
        self.processes = [p for p in self.processes if p.returncode is None]
        return not pids

    @classmethod
    def close_all(cls) -> None:
        """Closes all tests that have not been closed."""
        for test in list(cls._running):
            test.close()

    def stop_daemon(self, node: KIRANode, kill: bool = False) -> bool:
        """Stops kirad of the node, with `kill` like on a crash.

        Returns if it is not running anymore.
        """
        return node.stop_kirad(kill=kill)

    def start_daemon(self, node: KIRANode, timeout: float = 10.0) -> bool:
        """Starts kirad of the node again with the same NodeID and arguments.

        Returns if its API is up within `timeout`.
        """
        tid = self.topology.tid(node)
        args, wrapper = self._daemons[tid]
        kira_process = node.start(
            self.kirad_binary, *args, wrapper=wrapper, append=True
        )
        self.processes.append(kira_process)
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if node.is_up():
                return True
            time.sleep(0.1)
        return False

    def setup_otel(self, node: KIRANode) -> None:
        if node.is_up():
            raise NotImplementedError(
                "OpenTelemetry must be enabled before kirad is started"
            )

        otel_ip = next(self._otel_ips, None)
        assert otel_ip is not None, (
            f"Run out of IPs in {self._otel_ip} to assign to OTel interfaces"
        )

        # name in the node and in the switch, unique in both
        idx = self._namespaces.index(node)
        if_node, if_switch = f"otel{idx}", f"oteln{idx}"
        netns.connect([Veth(node, if_node, self._otel_node, if_switch)])
        self._otel_node.ip("link", "set", "dev", if_switch, "master", OTEL_BRIDGE)
        self._otel_node.ip("link", "set", "dev", if_switch, "up")

        # no automatic IPv6 address: don't gain KIRA connectivity via the switch
        node.ip("link", "set", "dev", if_node, "addrgenmode", "none")
        node.ip("link", "set", "dev", if_node, "up")
        node.ip(
            "address",
            "add",
            f"{otel_ip.exploded}/{self._otel_ip.prefixlen}",
            "dev",
            if_node,
        )
        node.ip("route", "add", "default", "dev", if_node)

    @cached_property
    def _otel_node(self) -> Namespace:
        """Namespace with a bridge connecting the nodes to the host's OTel collector."""
        logger.info("Initializing Otel Node ...")

        if all(
            env not in os.environ
            for env in [
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            ]
        ):
            logger.warning(
                "You haven't set any OTEL_EXPORTER_OTLP*_ENDPOINT environment variable."
                " OpenTelemetry probably won't work."
            )

        switch = Namespace(f"{self._ns_prefix}-otel")
        netns.create([switch])
        switch.ip("link", "add", OTEL_BRIDGE, "type", "bridge")
        switch.ip("link", "set", "dev", OTEL_BRIDGE, "up")
        switch.ip("link", "set", "dev", "lo", "up")

        # the host end stays in the namespace of this process for the connection
        host_if = f"otel-{self._ns_prefix.removeprefix('kira-')}"[
            : netns.MAX_IFNAME_LEN
        ]
        netns.ip_batch(
            [
                f"link add {host_if} type veth peer name otels netns {switch.id}",
                f"address add {next(iter(self._otel_ip.hosts())).exploded}"
                f"/{self._otel_ip.prefixlen} dev {host_if}",
                f"link set dev {host_if} up",
            ]
        )
        switch.ip("link", "set", "dev", "otels", "master", OTEL_BRIDGE)
        switch.ip("link", "set", "dev", "otels", "up")
        return switch

    def _display_node(self, node: KIRANode | T | None) -> str:
        match node:
            case KIRANode():
                return str(node)
            case None:
                return "???"
            case key:
                # also nodes on other hosts
                return self.topology.display(key)

    def _display_path(self, path: Path | None) -> str:
        if path is None:
            return "???"
        else:
            return ", ".join(self.topology.display(hop) for hop in path)

    def remote_host(self, ip: NodeIP) -> str | None:
        """The host emulating the node with the NodeIP, if it is not this one."""
        if self.cluster is None:
            return None
        try:
            tid = self.topology.topology_nodes[ip].tid
        except KeyError:
            return None
        host = self.cluster.host_of(tid)
        return None if host == self.cluster.local else host

    def traceroute(  # noqa: PLR0911,PLR0912,PLR0915
        self, start: KIRANode, dest: KIRANode, maxhops: int = 50, verbose: bool = False
    ) -> bool | None:
        """
        Follows the forwarding tables of the nodes from `start` to `dest`.

        The packet carries a stack of destination IPs: the NodeIP of `dest` at the
        bottom and on top of it the PathIPs of the path segments it is forwarded on.

        Returns None if the packet is forwarded to a node on another host, whose
        forwarding tables can't be followed from here.
        """
        current_hop = start
        current_ip = current_hop.node_id.to_node_ip()

        dst_hop = dest
        dst_ip = dst_hop.node_id.to_node_ip()
        stack: list[KiraIP] = [dst_ip]

        def log(action: str) -> None:
            if verbose:
                print(f"{current_hop:<3} : {action}")

        if verbose:
            print(f"Tracerouting from {current_hop} to {dst_ip} ({dst_hop}):")

        hc = 0
        while hc <= maxhops:
            # process the stack until the packet leaves the node
            while True:
                top = stack[-1]
                if isinstance(top, PathIP):
                    # PathIPs on arriving packets are swapped or popped
                    next_ip = current_hop.next_ip(top)
                    if next_ip is None:
                        log(f"ERR unknown  : {top}")
                        return False
                    if next_ip == current_ip:
                        # end of the path segment
                        stack.pop()
                        log(f"POP  Path-ID : {top} --> {stack[-1]}")
                        continue
                    path_str = self._display_path(
                        current_hop.path(next_ip.to_path_id())  # type: ignore -- PathIP
                    )
                    log(f"SWAP Path-ID : {top} --> {next_ip} ({path_str})")
                    stack[-1] = next_ip
                    break

                if top == current_ip:
                    if len(stack) == 1:
                        log("ACK")
                        return True
                    log(f"ERR : unexpected encapsulation of own NodeIP: {stack}")
                    return False

                # overlay hop: encapsulate with the PathIPs of the path segments
                labels = current_hop.encap_labels(top)
                if labels is None:
                    log(f"ERR unknown  : {top}")
                    return False
                for label in reversed(labels):
                    path_str = self._display_path(current_hop.path(label.to_path_id()))
                    log(f"PUSH Path-ID : {label} ({path_str})")
                    stack.append(label)
                break

            next_ip = current_hop.next_hop(stack[-1])
            if next_ip is None:
                print(f"{current_hop:<3} : ERR : Can't determine next ip")
                return False
            next_hop = self.topology.nodes.get(next_ip)
            if next_hop is None and (host := self.remote_host(next_ip)) is not None:
                log(
                    f"FORWARD to {self.topology.display(next_ip)} on host {host},"
                    " not traced further"
                )
                return None
            if next_hop is None:
                print(
                    f"{current_hop:<3} : ERR :"
                    f"Can't determine next hop based on IPv6: {next_ip}"
                )
                return False

            if current_hop != next_hop:
                hc += 1
                log(f"FORWARD to {next_hop}")

            current_hop = next_hop
            current_ip = next_ip

        # maxhop limit reached
        if verbose:
            print(f"{current_hop:<3} : HLIMIT = {maxhops} reached")
        return False


def _is_running(pid: int) -> bool:
    """Returns if the process exists and is not a zombie."""
    try:
        stat = pathlib.Path(f"/proc/{pid}/stat").read_text()
    except OSError:
        return False
    # the state follows the command name, which is in parentheses
    return stat.rpartition(")")[2].split()[0] != "Z"


# exit handlers run in reverse order, so this one runs early, while the daemons can
# still be found in the namespaces
atexit.register(KIRATest.close_all)
