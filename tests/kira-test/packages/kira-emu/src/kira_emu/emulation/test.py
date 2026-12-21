import atexit
import contextlib
import json
import logging
import os
import pathlib
import signal
import time
import uuid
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
    NodeIP,
    env_flag,
    get_ip_prefixes,
    set_ip_prefixes,
)
from networkx import Graph
from ns_emu import netns
from ns_emu.cluster import (
    Cluster,
    CreateVxlans,
    ForeignCableFactory,
    VxlanCableFactory,
)
from ns_emu.network import (
    Cable,
    EmulatedSegment,
    Network,
    Switch,
    SwitchPort,
)
from ns_emu.network.builders import HostBuilder, SwitchBuilder
from ns_emu.network.defaults import default_factories, default_steps, insert_after
from ns_emu.network.setup import BringUp, CreateNamespaces, SetSysctls
from ns_emu.topology import TopologyError

from kira_emu import requirements
from kira_emu.domain.node_names import config_names
from kira_emu.domain.topology import KIRATopology
from kira_emu.expected import LogicalView, SegmentConnection
from kira_emu.expected.traceroute import Traceroute
from kira_emu.node import KIRANode
from kira_emu.otel import OtelCollector

logger = logging.getLogger(__name__)

# the nodes forward packets for each other
FORWARDING_SYSCTLS = {
    "net.ipv6.conf.all.forwarding": 1,
    "net.ipv4.ip_forward": 1,
}

# bridge in the namespace of the OTel switch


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
        to nodes on other hosts over VXLAN (see `ns_emu.cluster`).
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
            cluster.assign(self.topology.topology, config_names)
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

        logger.info("Setting up the network ...")
        # namespaces of concurrent tests and of aborted runs must not collide
        self._ns_prefix = f"kira-{uuid.uuid4().hex[:8]}"
        self.otel = OtelCollector(
            self._ns_prefix, otel_ip or IPv4Network("10.42.0.0/24")
        )
        # deleted on close() from here on, also if the setup fails
        self.network = self._network(cluster)
        self.network.setup()
        self.logical: LogicalView[T] = LogicalView(
            self.topology.topology,
            self.network,
            self.topology.nodes.get,
            self.topology.tid_of,
        )

        # an entry for every neighbor and the multicast group on each interface
        neighbor_entries = sum(
            len(link.connections) for _, _, link in self.logical.links()
        )
        for problem in requirements.neighbor_limits(
            len(self.network.hosts), 2 * neighbor_entries
        ):
            logger.warning(problem)

        if self.network.switches:
            # behind a switch, the route doesn't tell which neighbor is the next hop
            self._link_local_owners: dict[IPv6Address, KIRANode] = {}
            for node in self.topology.nodes:
                node.link_local_owner = self._link_local_owner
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
            kira_process = node.daemons.kirad.start(
                kirad_binary, *args, wrapper=wrapper
            )
            self.processes.append(kira_process)
            self._daemons[tid] = (args, wrapper)

        if kellyd_binary is not None:
            logger.info("Starting kellyd ...")
            for node in self.topology.nodes:
                # kellyd waits for kirad
                self.processes.append(node.daemons.kellyd.start(kellyd_binary))

        # after kirad, so the DHT modules find it without waiting for a retry
        if dht_binary is not None:
            logger.info("Starting DHT modules ...")
            for node in self.topology.nodes:
                self.processes.append(node.daemons.dht.start(dht_binary))

        # after kira-dht, which it stores the names in
        if dns_binary is not None:
            logger.info("Starting DNS resolvers ...")
            for node in self.topology.nodes:
                self.processes.append(node.daemons.dns.start(dns_binary))

    def _network(self, cluster: Cluster | None) -> Network[T]:
        """The network of the topology, with KIRANodes as hosts that forward packets
        and, in a cluster, VXLAN cables to the nodes on other hosts.
        """
        configs = dict(self.topology.configs())

        def kira_node(tid: T, _attributes: object, ns_id: str) -> KIRANode:
            node = KIRANode(configs[tid], ns_id)
            self.topology.nodes[tid] = node
            return node

        factories = default_factories()
        steps = insert_after(
            default_steps(), CreateNamespaces, SetSysctls(FORWARDING_SYSCTLS)
        )
        if cluster is not None:
            factories += [VxlanCableFactory(cluster), ForeignCableFactory(cluster)]
            steps = insert_after(steps, BringUp, CreateVxlans(cluster))
        return Network(
            self.topology.physical_topology,
            self._ns_prefix,
            is_local=cluster.is_local if cluster is not None else None,
            builders=[HostBuilder(kira_node), SwitchBuilder()],
            factories=factories,
            steps=steps,
        )

    @property
    def cables(self) -> dict[tuple[T, T, int], Cable]:
        """The physical links by their edge (x, y, key) of the GML graph."""
        return self.network.cables

    @property
    def switches(self) -> dict[T, Switch]:
        return self.network.switches

    @property
    def segments(self) -> dict[str, EmulatedSegment]:
        return self.network.segments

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
        return self.network.cable(x, y, key)

    def cables_of(self, x: T) -> list[tuple[T, int, Cable]]:
        """The physical links of the node or switch x: the other end, key, link."""
        return self.network.cables_of(x)

    def blocked_links(self) -> list[SegmentConnection]:
        """The ways through segments whose switches drop frames between the members
        (see `SegmentConnection.block`).
        """
        return [
            connection
            for _, _, link in self.logical.links()
            for connection in link.segment_connections()
            if connection.blocked()
        ]

    def switch_port(self, node: T, switch: T, key: int = 0) -> SwitchPort:
        """The port of the node at the switch (the `key`th if there are more)."""
        return next(
            port
            for port in self.switches[switch].ports.values()
            if port.port.node == node and port.port.key == key
        )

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
        """Deletes the namespaces of the network and of the OTel switch, if created."""
        if hasattr(self, "network"):
            netns.delete(self.network.namespaces)
        if hasattr(self, "otel"):
            self.otel.close()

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
            for daemon in node.daemons.all()
            for pid in daemon.select(in_netns[node.id])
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
        return node.daemons.kirad.stop(kill=kill)

    def start_daemon(self, node: KIRANode, timeout: float = 10.0) -> bool:
        """Starts kirad of the node again with the same NodeID and arguments.

        Returns if its API is up within `timeout`.
        """
        tid = self.topology.tid(node)
        args, wrapper = self._daemons[tid]
        kira_process = node.daemons.kirad.start(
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
        """Connects the node to the OpenTelemetry collector of the host."""
        self.otel.connect(node, list(self.network.hosts.values()).index(node))

    def remote_host(self, ip: NodeIP) -> str | None:
        """The host emulating the node with the NodeIP, if it is not this one."""
        if self.cluster is None:
            return None
        try:
            tid = self.topology.tid_of(ip)
        except KeyError:
            return None
        host = self.cluster.host_of(tid)
        return None if host == self.cluster.local else host

    def traceroute(
        self, start: KIRANode, dest: KIRANode, maxhops: int = 50, verbose: bool = False
    ) -> bool | None:
        """Follows the forwarding tables of the nodes from `start` to `dest` (see
        `Traceroute`).
        """
        return Traceroute(self.topology, self.remote_host).follow(
            start, dest, maxhops, verbose
        )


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
