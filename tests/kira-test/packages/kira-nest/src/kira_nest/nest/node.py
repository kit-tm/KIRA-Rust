from __future__ import annotations

import base64
import contextlib
import json
import logging
import os
import pathlib
import re
import shlex
import shutil
import signal
import socket
import sys
import threading
import time
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from functools import cache, cached_property, singledispatchmethod
from ipaddress import (
    AddressValueError,
    IPv6Address,
    IPv6Network,
)
from itertools import chain
from subprocess import PIPE, Popen
from typing import Any, ClassVar, Literal
from urllib.parse import urlencode

import networkx as nx
import varlink
from kira_common.domain import (
    VICINITY_RADIUS,
    KiraIP,
    NodeID,
    NodeIP,
    Path,
    PathID,
    PathIP,
    get_ip_prefixes,
)
from kira_common.domain.forwarding import (
    FwdEntry,
    NodeIDEncapEntry,
    NodeIDFwdEntry,
    PathIDEntry,
    PathIDFwdEntry,
    PathIDSwapEntry,
)
from kira_common.node_config import NodeConfig
from nest.topology import Address, Node
from networkx import Graph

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


@dataclass(frozen=True)
class KIRANodeApi:
    """
    Raw access to the KIRA debug API of the node.

    Parsed outputs are exposed by the KIRANode class.
    """

    node: KIRANode
    _api_port: int = 8080

    def call(
        self,
        path: str,
        params: dict[str, str] | None = None,
        payload: str | None = None,
    ) -> str | None:
        cmd = f"curl localhost:{self._api_port}/{path}"
        if params is not None:
            # sadly curl doesn't support encoding params inside an url
            # using --data-urlencode key=value on a POST method-call
            cmd += "?" + urlencode(params)
        if payload:
            cmd += f" --data-raw '{payload}'"

        p = self.node.exec(cmd, logfile=PIPE)
        stdout, _ = p.communicate()
        return stdout.decode("utf-8") if p.returncode == 0 else None

    def routing_table(self) -> str | None:
        path = "_dev/routing-table"
        return self.call(path)

    def uln_table(self) -> str | None:
        path = "_dev/uln-table"
        return self.call(path)

    def vicinity_graph(self) -> str | None:
        path = "_dev/vicinity-graph"
        return self.call(path)

    def node_id(self) -> NodeID | None:
        path = "node-id"
        res = self.call(path)
        if res is None:
            return None
        res = json.loads(res)
        return NodeID.fromhex(res.get("node-id"))


type EntryType = Literal["single", "array", "dictionary"]
# Index of an element of a list or identifier of an element of a dictionary
type Selector = int | str | None


def varlink_selector(selector: Selector) -> dict[str, int | str] | None:
    """The selector as parameter of the DHT interface."""
    match selector:
        case None:
            return None
        case int():
            return {"index": selector}
        case str():
            return {"identifier": selector}


def python_selector(selector: dict[str, Any] | None) -> Selector:
    """The selector of a reply of the DHT interface."""
    if selector is None:
        return None
    return selector.get("index", selector.get("identifier"))


class DhtError(Exception):
    """A failed call of the DHT module of a node.

    `error` is the varlink error, e.g. `edu.kit.tm.telematics.kira.dht.NotFound`,
    if the DHT module answered at all, and `parameters` its parameters.
    """

    def __init__(
        self, message: str, error: str | None = None, parameters: Any = None
    ) -> None:
        super().__init__(message)
        self.error = error
        self.parameters = parameters

    @property
    def not_found(self) -> bool:
        return self.error == f"{KIRANodeDht.INTERFACE}.NotFound"


def connect_in_netns(netns: str, address: str) -> socket.socket:
    """Connects to the unix socket `address` in the network namespace.

    Abstract sockets are scoped per network namespace, so the socket is created
    by a new thread that entered it: The socket stays in it, the thread terminates.
    """

    def connect() -> socket.socket:
        with open(f"/run/netns/{netns}") as ns:
            os.setns(ns.fileno(), os.CLONE_NEWNET)
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(address)
        except BaseException:
            sock.close()
            raise
        return sock

    with ThreadPoolExecutor(max_workers=1) as executor:
        return executor.submit(connect).result()


@dataclass(eq=False)
class KIRANodeDht:
    """
    Access to the DHT module (kira-dht) of the node via its varlink interface.

    Keys are application keys (names), values are UTF-8 strings.
    The connection is kept open for all calls and reopened after it failed,
    e.g. after kira-dht restarted. Calls are serialized.
    """

    INTERFACE = "edu.kit.tm.telematics.kira.dht"
    # Fetches may wait for several timeouts of the DHT modules in a row
    TIMEOUT = 30.0
    # Answering `is_up` takes no time of the DHT
    UP_TIMEOUT = 1.0
    # Shared by all nodes: caches the parsed description of the interface
    _client: ClassVar[varlink.Client] = varlink.Client()

    node: KIRANode
    _socket: socket.socket | None = field(default=None, init=False, repr=False)
    # Handlers of the DHT interface and `org.varlink.service`, sharing the socket
    _dht: Any = field(default=None, init=False, repr=False)
    _service: Any = field(default=None, init=False, repr=False)
    _lock: threading.Lock = field(
        default_factory=threading.Lock, init=False, repr=False
    )

    def _connect(self) -> socket.socket:
        """The socket connected to the DHT module; opened if there is none."""
        if self._socket is None:
            sock = connect_in_netns(
                self.node.id,
                KIRANode.DHT_VARLINK.removeprefix("unix:").replace("@", "\0", 1),
            )
            try:
                sock.settimeout(self.UP_TIMEOUT)
                self._dht = self._client.open(self.INTERFACE, connection=sock)
                self._service = self._client.open(
                    "org.varlink.service", connection=sock
                )
            except BaseException:
                sock.close()
                raise
            self._socket = sock
        return self._socket

    def close(self) -> None:
        """Closes the connection to the DHT module

        The next call reopens it.
        """
        if self._socket is not None:
            with contextlib.suppress(OSError):
                self._socket.shutdown(socket.SHUT_RDWR)
            self._socket.close()
            self._socket = self._dht = self._service = None

    def _call(
        self, method: str, timeout: float, /, *, service: bool = False, **params: Any
    ) -> dict[str, Any]:
        """Calls a method of the DHT interface, or of `org.varlink.service`."""
        with self._lock:  # parallel socket calls to varlink are bad
            reused = self._socket is not None
            while True:
                try:
                    self._connect().settimeout(timeout)
                    handler = self._service if service else self._dht
                    return getattr(handler, method)(**params)
                except varlink.VarlinkError:
                    # Error reply of the called method
                    # The reply has been read completely: Connection can be reused
                    raise
                except OSError as e:
                    # Close connection as reply may still be in-flight
                    self.close()

                    # Fresh connection failed, only try connecting once
                    if not reused or isinstance(e, TimeoutError):
                        raise

                    # Try reconnecting to failed connection
                    reused = False
                except BaseException:
                    self.close()
                    raise

    def call(self, method: str, **params: Any) -> dict[str, Any]:
        """Calls a method of the DHT interface and returns the parameters of the reply.

        Raises `DhtError` if the call fails.
        """
        try:
            return self._call(method, self.TIMEOUT, **params)
        except varlink.VarlinkError as e:
            error = e.error()
            message = f"{method} failed: {error.removeprefix(self.INTERFACE + '.')}"
            if parameters := e.parameters():
                message += f" {parameters}"
            raise DhtError(message, error, parameters) from e
        except OSError as e:
            raise DhtError(f"{method} failed: {e}") from e

    def is_up(self) -> bool:
        """Returns if the DHT module serves its varlink interface."""
        try:
            self._call("GetInfo", self.UP_TIMEOUT, service=True)
        except (OSError, varlink.VarlinkError):
            return False
        return True

    def store(  # noqa: PLR0913, PLR0917
        self,
        key: str,
        value: str,
        entry_type: EntryType = "single",
        selector: Selector = None,
        lifetime: int | None = None,
        keep_alive: bool = False,
    ) -> int:
        """Stores the value; returns the granted lifetime in seconds.

        Elements of lists and dictionaries need a selector.
        """
        reply = self.call(
            "Put",
            key={"name": key},
            entry_type=entry_type,
            selector=varlink_selector(selector),
            value=base64.b64encode(value.encode("utf-8")).decode("ascii"),
            lifetime_secs=lifetime,
            keep_alive=keep_alive,
        )
        return reply["lifetime_secs"]

    def get(
        self,
        key: str,
        entry_type: EntryType | None = None,
        selector: Selector = None,
    ) -> tuple[EntryType, list[tuple[Selector, str]]]:
        """Returns the type of the entry and its elements with their selectors.

        Without a selector, all elements are returned. If `entry_type` is given,
        the entry must be of that type. Raises `DhtError`, also if there is no entry.
        """
        reply = self.call(
            "Get",
            key={"name": key},
            entry_type=entry_type,
            selector=varlink_selector(selector),
        )
        return reply["entry_type"], [
            (
                python_selector(element.get("selector")),
                base64.b64decode(element["value"]).decode("utf-8", "backslashreplace"),
            )
            for element in reply["elements"]
        ]

    def entry_type(self, key: str) -> EntryType | None:
        """Returns the type of the entry

        `None` if there is none.
        """
        try:
            return self.call("Stat", key={"name": key})["entry_type"]
        except DhtError as e:
            if e.not_found:
                return None
            raise

    def fetch(self, key: str) -> list[str]:
        """Returns the values of the entry"""
        try:
            _, elements = self.get(key)
        except DhtError as e:
            if e.not_found:
                return []
            raise
        return [value for _, value in elements]

    def local_entries(self) -> list[dict[str, Any]]:
        """Returns the entries stored locally on the node."""
        return self.call("DumpLocal")["entries"]


class KIRANode(Node):
    ENV_LOG_PATH = "KIRAD_LOG_PATH"
    # All nodes share the host's file system:
    # A socket file would be claimed by a single node.
    # _Abstract sockets_ are scoped per network namespace.
    KIRAD_VARLINK = "unix:@edu.kit.tm.telematics.kira"
    DHT_VARLINK = "unix:@edu.kit.tm.telematics.kira.dht"

    def __init__(
        self,
        config: NodeConfig,
    ) -> None:
        super().__init__(config.name)

        self.config: NodeConfig = config
        self.__node_id: NodeID | None = None

    def exec(
        self, cmd: str, env_vars: dict | None = None, logfile: Any = None
    ) -> Popen:
        """
        Execute a command in the node's namespace.
        """
        if env_vars is None:
            env_vars = os.environ.copy()
        if logfile is None:
            logger.debug("No logfile provided, using stdout")
        return Popen(
            f"ip netns exec {self.id} {cmd}",
            shell=True,
            env=env_vars,
            stdout=logfile,
            stderr=logfile,
        )

    @cached_property
    def api(self) -> KIRANodeApi:
        return KIRANodeApi(self)

    @cached_property
    def dht(self) -> KIRANodeDht:
        return KIRANodeDht(self)

    @cached_property
    def logfile(self) -> pathlib.Path:
        raw_log_path = os.environ.get(self.ENV_LOG_PATH)
        if raw_log_path is None:
            log_path = pathlib.Path("log").resolve()
        else:
            log_path = pathlib.Path(raw_log_path).resolve()
        log_path.mkdir(parents=True, exist_ok=True)
        return log_path / f"{self:02}.log"

    @property
    def dht_logfile(self) -> pathlib.Path:
        return self.logfile.with_suffix(".dht.log")

    def start(
        self,
        binary: pathlib.Path,
        *args: str,
        wrapper: str | None = None,
        append: bool = False,
    ) -> Popen:
        """Starts kirad in the node's namespace.

        With `append`, the log file is continued (e.g., on a restart) instead
        of truncated.
        """
        env_vars = os.environ.copy()
        env_vars["RUST_LOG_STYLE"] = "never"
        env_vars["NO_COLOR"] = "1"
        env_vars["RUST_LOG"] = env_vars.get("RUST_LOG", "info")
        env_vars["RUST_BACKTRACE"] = "1"
        env_vars["KIRAD_VARLINK"] = self.KIRAD_VARLINK

        arg: str = " ".join(args)
        with (
            open(self.logfile, "a" if append else "w") as f,
        ):
            if append:
                f.write(f"\n===== kirad of {self} restarted =====\n\n")
                f.flush()
            wrapper = f"{wrapper} -- " if wrapper else ""
            return self.exec(
                f"{wrapper}'{binary}' --root-id '{self.config.node_id}' {arg} && exit",
                logfile=f,
                env_vars=env_vars,
            )

    def start_dht(self, binary: pathlib.Path, *args: str) -> Popen:
        """Starts the DHT module (kira-dht) in the node's namespace.

        It follows kirad of the node on its own, also across restarts of kirad.
        Its other options can be set by the `KIRA_DHT_*` environment variables.
        """
        env_vars = os.environ.copy()
        env_vars["RUST_LOG_STYLE"] = "never"
        env_vars["NO_COLOR"] = "1"
        env_vars["RUST_LOG"] = env_vars.get("RUST_LOG", "info")
        env_vars["RUST_BACKTRACE"] = "1"
        env_vars["KIRA_DHT_KIRAD"] = self.KIRAD_VARLINK
        env_vars["KIRA_DHT_VARLINK"] = self.DHT_VARLINK

        with open(self.dht_logfile, "w") as f:
            return self.exec(
                shlex.join([str(binary), *args]) + " && exit",
                logfile=f,
                env_vars=env_vars,
            )

    def kirad_pids(self) -> list[int]:
        """Returns the process ids of kirad in the node's namespace."""
        p = Popen(["ip", "netns", "pids", self.id], stdout=PIPE)
        stdout, _ = p.communicate()
        if p.returncode != 0:
            return []
        pids = []
        for pid in stdout.decode().split():
            try:
                comm = pathlib.Path(f"/proc/{pid}/comm").read_text().strip()
            except OSError:
                continue  # already terminated
            if comm == "kirad":
                pids.append(int(pid))
        return pids

    def stop_kirad(self, timeout: float = 5.0, kill: bool = False) -> bool:
        """Stops kirad of the node, killing it if it doesn't terminate within `timeout`.

        With `kill`, kirad is killed right away like on a crash, so it can't clean up.
        Returns if kirad is not running anymore.
        """
        signals = (signal.SIGKILL,) if kill else (signal.SIGTERM, signal.SIGKILL)
        for sig in signals:
            for pid in self.kirad_pids():
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, sig)
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                if not self.kirad_pids():
                    return True
                time.sleep(0.1)
            logger.warning(f"kirad of {self} did not stop on {sig.name}")
        return not self.kirad_pids()

    def is_up(self) -> bool:
        path = "node-id"
        res = self.api.call(path)
        if res is None:
            return False
        res = json.loads(res)
        return "node-id" in res

    def is_down(self) -> bool:
        return not self.is_up()

    def ping(
        self,
        destination_address: Address,
        preload: int = 1,
        packets: int = 5,
        verbose: int = 2,
        timeout: int = 1,
    ) -> bool:
        # overwrite ping to support timeout
        dst_addr = destination_address.get_addr(with_subnet=False)
        if verbose not in [0, 1, 2]:
            raise ValueError(
                f"Verbose parameter value is {verbose}. It should be 0, 1 or 2."
            )

        if verbose == 2:  # noqa: PLR2004
            print()
            print(
                f"=== PING from {self.name} to "
                f"{destination_address.get_addr(with_subnet=False)} ==="
            )
            print()

        p = self.exec(
            f"ping -l {preload} -c {packets} -W {timeout} {dst_addr}",
            logfile=sys.stdout if verbose else PIPE,
        )
        status = p.wait() == 0

        if verbose == 1:
            print()
            if status is True:
                print(f"SUCCESS : === PING from {self.name} to {dst_addr} ===")
            elif status is False:
                print(f"FAILURE: === PING from {self.name} to {dst_addr} ===")
            print()

        return status

    @property
    def node_id(self) -> NodeID:
        # cache NodeID of running KIRA instance
        if self.__node_id is not None:
            return self.__node_id

        # WARNING: Restarting KIRA daemon with different ID
        # will result in outdated information
        self.__node_id = self.api.node_id()
        return self.__node_id or self.config.node_id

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

        # lookup nftables forwardmap for translation
        require_nft()
        cmd = f"nft get element ip6 kira forwardmap {{ {ip} }}"
        p = self.exec(cmd, logfile=PIPE)
        stdout, stderr = p.communicate()
        if p.returncode != 0:
            # usually the element doesn't exist
            error = stderr.decode("utf-8").strip()
            logger.debug(f"{ip} unknown to node {self}: {error}")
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

        logger.error(f"{ip} unknown to node {self}: Parsing of output failed: {stdout}")
        return None

    @next_ip.register
    def next_ip_decap(self, ip: NodeIP) -> KiraIP | None:
        """
        Determines the next KiraIP of an decapsulated packet (without PathIP).
        """

        # lookup ip route
        cmd = f"ip -6 -j route get {ip}"
        p = self.exec(cmd, logfile=PIPE)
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

        logger.error(f"Unexpected route for {ip} on node {self}: {result}")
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
        p = self.exec(cmd, logfile=PIPE)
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
            dev = result.get("dev")

            cmd = "ip -6 -j route show"
            p = self.exec(cmd, logfile=PIPE)
            stdout, _ = p.communicate()
            if p.returncode != 0:
                logger.error(f"{ip} unknown to node {self}")
                return None
            # parse output
            stdout = stdout.decode("utf-8")
            routes = json.loads(stdout)

            # find NODE_IP dev <dev> entry to obtain NODE_IP
            next_hop = None
            for route in routes:
                if route.get("dev") == dev and route.get("protocol") == "static":
                    dst = route.get("dst")
                    try:
                        dst = IPv6Address(dst)
                    except AddressValueError:
                        continue

                    if dst in get_ip_prefixes().node_ip:
                        # HACK: this only works in unswitched networks
                        #       where one node is reachable per interface
                        if next_hop is not None:
                            raise NotImplementedError(
                                "Finding next hop in switched networks not implemented"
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

            return self.node_id.to_node_ip()

        # OPTION 4: Physical neighbor
        elif "dst" in result and IPv6Address(result["dst"]) == ip:
            assert ip in get_ip_prefixes().node_ip
            return NodeIP(ip)

        logger.error(f"Unexpected route for {ip} on node {self}: {result}")
        return None

    def paths_routing_table(self) -> Iterator[Path] | None:
        """Returns an iterator over all active routing table paths."""
        routing_table = self.api.routing_table()
        if routing_table is None:
            return None

        # find all paths
        r_path = re.compile(
            r"active_path:\s+Some\(\s+Path\s+{\s+ids:\s+\[([\s\w(:),]+)\]",
            flags=re.MULTILINE,
        )
        r_nid = re.compile(r"NodeId\(([\w]+)\),")

        for path_match in r_path.finditer(routing_table):
            path_str = path_match.group(1)
            yield Path(
                NodeID.fromhex(nid_match.group(1))
                for nid_match in r_nid.finditer(path_str)
            )

    def contacts(self) -> Iterator[NodeID] | None:
        """Returns an iterator over all contacts in the routing table."""
        paths_rt = self.paths_routing_table()
        if paths_rt is None:
            return None

        yield from (path[-1] for path in paths_rt)

    def vicinity_graph(self) -> Graph | None:
        """
        Returns the vicinity graph of the node.

        The topology-IDs of the Graph are NodeIDs.
        """

        vicinity_raw = self.api.vicinity_graph()
        if vicinity_raw is None:
            return None

        # Parse neighbor relationships
        node_id_re = re.compile(r"NodeId\((\w+)\)")
        vicinity_graph = Graph()
        entry_re = re.compile(
            r"NodeId\((\w+)\): \[([^]]*?)\]",
            re.DOTALL,  # match newline
        )
        for match in entry_re.finditer(vicinity_raw):
            vid = NodeID.fromhex(match.group(1))
            neighbors = match.group(2)

            neighbor_ids = node_id_re.findall(neighbors)
            for nid in neighbor_ids:
                uid = NodeID.fromhex(nid)
                vicinity_graph.add_edge(vid, uid)

        return vicinity_graph

    def paths_vicinity(self) -> Iterator[Path] | None:
        root = self.node_id  # we are the root of our vicinity graph
        vicinity_graph = self.vicinity_graph()
        if vicinity_graph is None:
            return None

        for v in vicinity_graph:
            if v == root:
                continue

            yield from (
                Path(path[1:])  # exclude root
                for path in nx.all_simple_paths(
                    vicinity_graph, root, v, cutoff=VICINITY_RADIUS
                )
            )

    # FIXME: Only consider nodes in the vicinity graph
    # if they where synced aka have a vicinity_ssn
    def vicinity(self) -> Iterator[NodeID] | None:
        vicinity_graph = self.vicinity_graph()
        if vicinity_graph is None:
            return None
        yield from (node for node in vicinity_graph if node != self.node_id)

    def vicinity_edges(self) -> Iterator[tuple[NodeID, NodeID]] | None:
        vicinity_graph = self.vicinity_graph()
        if vicinity_graph is None:
            return None
        yield from vicinity_graph.edges

    def path(self, of: PathID) -> Path | None:
        """
        Translate a PathIP into its corresponding path of NodeIDs.

        If the node doesn't know the Path to the PathIP None is returned.
        """

        # usually a path used is in some routing table
        # but just to be sure we check the vicinity too
        paths_rt = self.paths_routing_table() or []
        paths_vicinity = self.paths_vicinity() or []
        paths = chain(paths_rt, paths_vicinity)

        for path in paths:
            if of == path.to_path_id():
                return path
        return None

    def missing_vicinity_path_setups(
        self,
    ) -> Iterator[PathIDEntry] | None:
        """Returns the missing PathID entries of the vicinity or None on errors."""
        # not a generator itself, otherwise returning None would only end the iteration
        vicinity_paths = self.paths_vicinity()
        if vicinity_paths is None:
            return None
        return self._missing_vicinity_path_setups(vicinity_paths)

    def _missing_vicinity_path_setups(
        self, vicinity_paths: Iterator[Path]
    ) -> Iterator[PathIDEntry]:
        for path in vicinity_paths:
            in_path = Path([self.node_id, *path])
            out_path = path

            in_path_ip = in_path.to_path_ip()
            out_path_ip = out_path.to_path_ip()

            if self.next_ip(in_path_ip) is None:
                yield PathIDSwapEntry(in_path, out_path)
            if (
                self.next_hop(out_path_ip) is None
            ):  # TODO: figure out if we do penultimate hop popping (I don't think so)
                yield PathIDFwdEntry(out_path)

    def missing_pathsetups_rt(self) -> Iterator[FwdEntry] | None:
        """Returns the missing entries for routing table paths or None on errors."""
        # not a generator itself, otherwise returning None would only end the iteration
        rt_paths = self.paths_routing_table()
        if rt_paths is None:
            return None
        return self._missing_pathsetups_rt(rt_paths)

    def _missing_pathsetups_rt(self, rt_paths: Iterator[Path]) -> Iterator[FwdEntry]:
        for path in rt_paths:
            dest = path.destination()
            ulneighbor = len(path) == 1
            dest_ip = dest.to_node_ip()
            next_ip = self.next_ip(dest_ip)

            out_path = path
            out_path_id = path.to_path_id()
            out_path_ip = out_path_id.to_path_ip()

            if ulneighbor:
                # underlay neighbors don't need encapsulation routes
                if next_ip is None:
                    yield NodeIDFwdEntry(dest)
            else:
                if next_ip != out_path_ip:
                    yield NodeIDEncapEntry(dest, out_path)
                if self.next_hop(out_path_ip) is None:
                    yield PathIDFwdEntry(out_path)

    def __format__(self, fmt: str) -> str:
        return f"{self.name:{fmt}}"

    def __str__(self) -> str:
        return self.__format__("")

    def __eq__(self, other: Any) -> bool:
        return other is KIRANode and self.name == other.name

    def __hash__(self) -> int:
        return hash(self.name)
