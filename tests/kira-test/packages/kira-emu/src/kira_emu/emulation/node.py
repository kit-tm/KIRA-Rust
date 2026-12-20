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
import struct
import sys
import threading
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from functools import cache, cached_property, singledispatchmethod
from ipaddress import (
    AddressValueError,
    IPv6Address,
    IPv6Network,
)
from itertools import chain
from subprocess import PIPE, Popen, TimeoutExpired, run
from typing import Any, ClassVar, Literal
from urllib.parse import urlencode

import dns.edns
import dns.exception
import dns.message
import dns.name
import dns.query
import dns.rcode
import dns.update
import networkx as nx
import varlink
from kira_common.domain import (
    ENV_NO_KEY_ROUTING,
    VICINITY_RADIUS,
    KiraIP,
    NodeID,
    NodeIP,
    Path,
    PathID,
    PathIP,
    forwarding_mode,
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
from networkx import Graph

from kira_emu import netns
from kira_emu.netns import Namespace

logger = logging.getLogger(__name__)


# A packet is encapsulated at most once per path segment.
MAX_ENCAP_LABELS = 2

# eBPF program and map of the SRv6 forwarding (see kira-forwarding-common)
EBPF_INGRESS_PROGRAM = "kira_ingress"
EBPF_PATH_TABLE = "PATH_TABLE"
EBPF_ACTION_SWAP = 1
EBPF_ACTION_END = 2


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
    """Access to the REST API of kellyd on the node."""

    node: KIRANode

    def kelly(
        self,
        path: str,
        params: dict[str, str] | None = None,
        post: bool = False,
        port: int = 8081,
        timeout: float = 120,
    ) -> dict | None:
        """Calls the REST API of kellyd and returns the decoded JSON response."""
        url = f"localhost:{port}/kelly/{path}"
        if params:
            url += "?" + urlencode(params)
        method = "-X POST " if post else ""
        p = self.node.exec(
            f"curl -sf --max-time {timeout} {method}'{url}'", logfile=PIPE
        )
        stdout, _ = p.communicate()
        if p.returncode != 0:
            return None
        try:
            return json.loads(stdout)
        except json.decoder.JSONDecodeError:
            return None

    def kelly_discover(
        self, completion: int = 2, requery: int | None = None, monitor: bool = False
    ) -> dict | None:
        """Runs a KeLLy topology discovery and returns the discovered topology.

        `requery` limits the rounds of queries to nodes with missing links, which are
        queried until none is left by default.
        """
        params = {
            "completion": str(completion),
            "monitor": str(monitor).lower(),
        }
        if requery is not None:
            params["requery"] = str(requery)
        return self.kelly("discover", params, post=True)

    def kelly_topology(self) -> dict | None:
        return self.kelly("topology")

    def kelly_is_up(self) -> bool:
        """Returns if kellyd answers on its REST API."""
        return self.kelly("stats", timeout=1) is not None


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


def connect_in_netns(ns: Namespace, address: str) -> socket.socket:
    """Connects to the unix socket `address` in the network namespace.

    Abstract sockets are scoped per network namespace, so the socket is created
    while the calling thread entered it: The socket stays in it.
    """
    with ns.entered():
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(address)
        except BaseException:
            sock.close()
            raise
    return sock


@dataclass(frozen=True)
class DnsUpdateResult:
    """The response to a DNS UPDATE.

    `rcode` is its RCODE, e.g. `NOERROR` or `REFUSED`, and `lease` the lease in seconds
    the server granted (Update Lease option), if any.
    """

    rcode: str
    lease: int | None


_OPTION_UPDATE_LEASE = 2
_OPTION_LEASE_MIN_LEN = 4


def dns_update(
    ns: Namespace,
    zone: str,
    name: str,
    address: IPv6Address | None,
    *,
    lease: int | None = None,
    timeout: float = 5.0,
    port: int = 53,
) -> DnsUpdateResult:
    """Sends a DNS UPDATE of `name` to the DNS server at `[::1]:port` in `ns`.

    With an `address`, its AAAA record is added; without, the AAAA records of the
    name are deleted. `lease` is the requested lease in seconds (RFC 9664).
    """
    update = dns.update.Update(dns.name.from_text(zone, origin=dns.name.root))
    owner = dns.name.from_text(name, origin=dns.name.root)

    if address is None:
        update.delete(owner, "AAAA")
    else:
        update.add(owner, 60, "AAAA", str(address))

    if lease is not None:
        option = dns.edns.GenericOption(_OPTION_UPDATE_LEASE, struct.pack("!I", lease))
        update.use_edns(edns=0, options=[option])

    # the socket stays in the namespace it was created in
    with ns.entered():
        sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    with sock:
        response = dns.query.udp(update, "::1", timeout=timeout, port=port, sock=sock)

    granted_lease = next(
        (
            struct.unpack_from("!I", opt.to_wire())[0]
            for opt in response.options
            if opt.otype == _OPTION_UPDATE_LEASE
            and len(opt.to_wire()) >= _OPTION_LEASE_MIN_LEN
        ),
        None,
    )
    return DnsUpdateResult(dns.rcode.to_text(response.rcode()), granted_lease)


@dataclass(eq=False)
class VarlinkService:
    """
    Access to a varlink service of the node, e.g. of kirad or kira-dht.

    The connection is kept open for all calls and reopened after it failed,
    e.g. after the service restarted. Calls are serialized.
    """

    # the interface and the address (in the namespace of the node) of the service
    INTERFACE: ClassVar[str]
    ADDRESS: ClassVar[str]
    TIMEOUT: ClassVar[float] = 10.0
    # Shared by all nodes: caches the parsed descriptions of the interfaces
    _client: ClassVar[varlink.Client] = varlink.Client()

    node: KIRANode
    _socket: socket.socket | None = field(default=None, init=False, repr=False)
    # Handlers of the interface and `org.varlink.service`, sharing the socket
    _interface: Any = field(default=None, init=False, repr=False)
    _service: Any = field(default=None, init=False, repr=False)
    _lock: threading.Lock = field(
        default_factory=threading.Lock, init=False, repr=False
    )

    def _connect(self, timeout: float) -> socket.socket:
        """The socket connected to the service, opened if there is none."""
        if self._socket is None:
            sock = connect_in_netns(
                self.node, self.ADDRESS.removeprefix("unix:").replace("@", "\0", 1)
            )
            try:
                sock.settimeout(timeout)
                self._interface = self._client.open(self.INTERFACE, connection=sock)
                self._service = self._client.open(
                    "org.varlink.service", connection=sock
                )
            except BaseException:
                sock.close()
                raise
            self._socket = sock
        return self._socket

    def close(self) -> None:
        """Closes the connection to the service.

        The next call reopens it.
        """
        if self._socket is not None:
            with contextlib.suppress(OSError):
                self._socket.shutdown(socket.SHUT_RDWR)
            self._socket.close()
            self._socket = self._interface = self._service = None

    def _call(
        self, method: str, timeout: float, /, *, service: bool = False, **params: Any
    ) -> dict[str, Any]:
        """Calls a method of the interface, or of `org.varlink.service`."""
        with self._lock:  # parallel socket calls to varlink are bad
            reused = self._socket is not None
            while True:
                try:
                    self._connect(timeout).settimeout(timeout)
                    handler = self._service if service else self._interface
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


@dataclass(eq=False)
class KIRANodeKirad(VarlinkService):
    """
    Access to kirad of the node via its northbound varlink interface.

    NodeIDs are hexadecimal strings in the replies.
    """

    INTERFACE = "edu.kit.tm.telematics.kira"
    ADDRESS = "unix:@edu.kit.tm.telematics.kira"
    # requests wait for R²/KAD, which may be busy while the network converges
    TIMEOUT = 10.0

    def call(self, method: str, **params: Any) -> dict[str, Any] | None:
        """Calls a method of the interface and returns the parameters of the reply.

        Returns None if the call fails, e.g. if kirad isn't running.
        """
        try:
            return self._call(method, self.TIMEOUT, **params)
        except (OSError, varlink.VarlinkError) as e:
            logger.debug(f"{self.node}: {method} of kirad failed: {e}")
            return None

    def node_id(self) -> NodeID | None:
        """The NodeID of kirad, None if it doesn't answer."""
        reply = self.call("GetNodeId")
        return None if reply is None else NodeID.fromhex(reply["node_id"])

    def node_info(self) -> dict[str, Any] | None:
        """The node and how KIRA is configured on it (`GetNodeInfo`), None if kirad
        doesn't answer.

        Has the `node_id`, the `address` (NodeIP), the `node_ip_prefix`,
        `path_ip_prefix` and `key_ip_prefix` (e.g. `fc00::/16`) and whether the node
        routes packets to KeyIPs (`key_routing`).
        """
        return self.call("GetNodeInfo")

    def routing_table(self) -> dict[str, Any] | None:
        """The routing table of kirad (`GetRoutingTable`), None if it doesn't answer.

        `root`, `bucket_size`, `buckets` with their `index`, `ranges`, `full`
        and `contacts`, and the `protected` contacts. A contact has its `id`,
        `valid`, `uln` and its `path` (without this node, ending with the contact;
        empty without path).
        """
        reply = self.call("GetRoutingTable")
        return None if reply is None else reply["routing_table"]

    def underlay_neighbor_table(
        self, state: str | None = None, interface_id: int | None = None
    ) -> dict[str, Any] | None:
        """The underlay neighbor table of kirad (`GetUnderlayNeighborTable`), None if
        it doesn't answer.

        Has the `state_seq_nr` of the node and the `neighbors` with their `id`,
        `interface_id`, `connection_id` and the `state` of the link (`tentative` or
        `bidirectional`). Only the neighbors with the link in `state` and on the
        interface `interface_id` are included, if given.
        """
        filters = {"state": state, "interface_id": interface_id}
        reply = self.call(
            "GetUnderlayNeighborTable",
            **{name: value for name, value in filters.items() if value is not None},
        )
        return None if reply is None else reply["underlay_neighbor_table"]

    def key_route(self, key: NodeID) -> dict[str, Any] | None:
        """Where the forwarding tier of kirad routes packets to the KeyIP of `key`
        (`KeyRoute`), None if kirad doesn't answer.

        Has the `target`: `local` or `via` with the `subnet` (`prefix` and `length`)
        of keys containing the key, and for `via` the `contact` the packets are
        forwarded to, or `unroutable`.
        """
        reply = self.call("KeyRoute", key=key.hex())
        return None if reply is None else reply["key_route"]

    @contextlib.contextmanager
    def monitor(
        self,
        contacts: bool = False,
        buckets: bool = False,
        underlay: bool = False,
        initial: bool = True,
        timeout: float = 10.0,
    ) -> Iterator[Iterator[dict[str, Any]]]:
        """Subscribes to the changes of kirad's routing state (`MonitorRoutingTable`),
        on a connection of its own, which is closed on exit.

        Yields the notifications selected by `contacts`, `buckets` and `underlay`.
        Each has exactly one of `contact`, `routing_table`, `bucket` and
        `underlay_neighbor_table`. With `initial`, the current state comes first.
        Waiting longer than `timeout` seconds for a notification raises
        `TimeoutError`.
        """
        sock = connect_in_netns(
            self.node, self.ADDRESS.removeprefix("unix:").replace("@", "\0", 1)
        )
        try:
            sock.settimeout(timeout)
            interface = self._client.open(self.INTERFACE, connection=sock)
            notifications = interface.MonitorRoutingTable(
                initial=initial,
                contacts=contacts,
                buckets=buckets,
                underlay=underlay,
                _more=True,
            )
            yield (
                {field: value for field, value in n.items() if value is not None}
                for n in notifications
            )
        finally:
            sock.close()

    def vicinity_graph(self) -> dict[str, Any] | None:
        """The vicinity graph of kirad (`GetVicinityGraph`), None if it doesn't answer.

        Has the `root` (this node) and the `nodes` including the root, with their `id`,
        `distance` from the root, `observed_ssn`, `synced_ssn` and `neighbors`.
        """
        reply = self.call("GetVicinityGraph")
        return None if reply is None else reply["vicinity_graph"]


@dataclass(eq=False)
class KIRANodeDht(VarlinkService):
    """
    Access to the DHT module (kira-dht) of the node via its varlink interface.

    Keys are application keys (names), values are UTF-8 strings.
    """

    INTERFACE = "edu.kit.tm.telematics.kira.dht"
    ADDRESS = "unix:@edu.kit.tm.telematics.kira.dht"
    # A routed request of the DHT is tried 3 times before it times out, about 30 s,
    # and a put may need 3 of them: a Stat for the revision, the write and its retry
    TIMEOUT = 90.0
    # Answering `is_up` takes no time of the DHT
    UP_TIMEOUT = 1.0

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


class KIRANode(Namespace):
    """An emulated node: kirad in a network namespace of its own."""

    ENV_LOG_PATH = "KIRAD_LOG_PATH"
    # All nodes share the host's file system:
    # A socket file would be claimed by a single node.
    # _Abstract sockets_ are scoped per network namespace.
    KIRAD_VARLINK = KIRANodeKirad.ADDRESS
    DHT_VARLINK = KIRANodeDht.ADDRESS
    # directory for the message statistics of kirad (`<node>.json`, see kira_emu.stats)
    ENV_STATS_DIR = "KIRA_STATS_DIR"

    DEFAULT_DNS_ZONE = "kira.internal"
    dns_zone = os.environ.get("KIRA_DNS_ZONE", DEFAULT_DNS_ZONE)

    def __init__(
        self,
        config: NodeConfig,
        ns_id: str,
    ) -> None:
        super().__init__(ns_id)

        self.name = config.name
        self.config: NodeConfig = config
        # binary of the last started kirad, which identifies its processes
        self.__kirad_binary: pathlib.Path | None = None
        self.__kellyd_binary: pathlib.Path | None = None
        self.__dht_binary: pathlib.Path | None = None
        self.__dns_binary: pathlib.Path | None = None
        # whether kirad routes packets to KeyIPs (key-based routing)
        self.key_routing = True
        self.__node_id: NodeID | None = None
        self.__path_table_id: int | None = None
        # the NodeIP of the node with a link-local address, set by the test when a
        # neighbor can't be told by its route (several neighbors on one interface)
        self.link_local_owner: Callable[[IPv6Address], NodeIP | None] | None = None

    def exec(
        self, cmd: str, env_vars: dict | None = None, logfile: Any = None
    ) -> Popen:
        """
        Execute a shell command in the node's namespace.
        """
        if env_vars is None:
            env_vars = os.environ.copy()
        if logfile is None:
            logger.debug("No logfile provided, using stdout")
        return self.popen(
            cmd,
            shell=True,
            env=env_vars,
            stdout=logfile,
            stderr=logfile,
        )

    @cached_property
    def dns_name(self) -> str:
        """The DNS label kira-dns registers for this node (derived from its name)."""
        label = re.sub(r"[^a-z0-9-]", "-", self.name.lower()).strip("-")[:63]
        return label or "node"

    @property
    def fqdn(self) -> str:
        """The name other nodes resolve this node with, e.g. `k11.kira.internal`."""
        return f"{self.dns_name}.{self.dns_zone}"

    def resolve(self, name: str, timeout: float = 10.0) -> list[IPv6Address]:
        """Resolves the name in the node's namespace like any application does.

        Uses `getaddrinfo(3)` (via `getent ahosts`), so the result depends on
        the resolver configuration of the namespace (see `/etc/netns/`).
        """
        try:
            res = run(
                ["ip", "netns", "exec", self.id, "getent", "ahosts", name],
                capture_output=True,
                text=True,
                timeout=timeout,
                check=False,
            )
        except TimeoutExpired:
            return []
        addrs = []
        for line in res.stdout.splitlines():
            with contextlib.suppress(AddressValueError, IndexError):
                addr = IPv6Address(line.split()[0])
                if addr not in addrs:
                    addrs.append(addr)
        return addrs

    @cached_property
    def api(self) -> KIRANodeApi:
        return KIRANodeApi(self)

    @cached_property
    def dht(self) -> KIRANodeDht:
        return KIRANodeDht(self)

    @cached_property
    def kirad(self) -> KIRANodeKirad:
        return KIRANodeKirad(self)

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

    @property
    def dns_logfile(self) -> pathlib.Path:
        return self.logfile.with_suffix(".dns.log")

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
        # message statistics of kirad (STATS_INTERVAL is passed through as well)
        stats_dir = env_vars.get(self.ENV_STATS_DIR)
        if stats_dir:
            stats_path = pathlib.Path(stats_dir).resolve()
            stats_path.mkdir(parents=True, exist_ok=True)
            env_vars["BENCH_PATH"] = str(stats_path / f"{self:02}.json")
        # also overrides a variable set for kiratest
        env_vars[ENV_NO_KEY_ROUTING] = "false" if self.key_routing else "true"

        arg: str = " ".join(args)
        self.__kirad_binary = binary.resolve()
        with (
            open(self.logfile, "a" if append else "w") as f,
        ):
            if append:
                f.write(f"\n===== kirad of {self} restarted =====\n\n")
                f.flush()
            wrapper = f"{wrapper} -- " if wrapper else ""
            # the shell is replaced by kirad (or the wrapper)
            return self.exec(
                f"exec {wrapper}'{binary}' --root-id '{self.config.node_id}' {arg}",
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
        self.__dht_binary = binary.resolve()

        with open(self.dht_logfile, "w") as f:
            return self.exec(
                shlex.join([str(binary), *args]) + " && exit",
                logfile=f,
                env_vars=env_vars,
            )

    def start_dns(self, binary: pathlib.Path, *args: str) -> Popen:
        """Starts the DNS resolver (kira-dns) in the node's namespace.

        It registers the node under `dns_name` and resolves the names of the zone at
        `[::1]:53`, via kira-dht of the node. Its other options can be set by the
        `KIRA_DNS_*` environment variables.
        """
        env_vars = os.environ.copy()
        env_vars["RUST_LOG_STYLE"] = "never"
        env_vars["NO_COLOR"] = "1"
        env_vars["RUST_LOG"] = env_vars.get("RUST_LOG", "info")
        env_vars["RUST_BACKTRACE"] = "1"
        env_vars["KIRA_DNS_KIRAD"] = self.KIRAD_VARLINK
        env_vars["KIRA_DNS_DHT"] = self.DHT_VARLINK
        env_vars["KIRA_DNS_ZONE"] = self.dns_zone
        self.__dns_binary = binary.resolve()

        # each node needs its own name as all nodes share the same hostname
        cmd = [str(binary), "--name", self.dns_name, *args]
        with open(self.dns_logfile, "w") as f:
            return self.exec(shlex.join(cmd) + " && exit", logfile=f, env_vars=env_vars)

    def _qualify(self, name: str) -> str:
        """The name relative to the DNS zone or ending with it, fully qualified."""
        name = name.rstrip(".")
        if name == self.dns_zone or name.endswith(f".{self.dns_zone}"):
            return name
        return f"{name}.{self.dns_zone}"

    def register_name(
        self, name: str, lease: int = 3600, timeout: float = 5.0
    ) -> DnsUpdateResult:
        """Registers the NodeIP of the node under the name, e.g. a service name.

        Sends a DNS UPDATE to kira-dns of the node, requesting `lease` seconds. The
        registration lasts for the lease granted in the result, unless registered again.
        The name is relative to the zone or ends with it.
        """
        return dns_update(
            self,
            self.dns_zone,
            self._qualify(name),
            self.config.ipv6,
            lease=lease,
            timeout=timeout,
        )

    def deregister_name(self, name: str, timeout: float = 5.0) -> DnsUpdateResult:
        """Removes the registration of the node under the name with a DNS UPDATE."""
        return dns_update(
            self, self.dns_zone, self._qualify(name), None, timeout=timeout
        )

    def kirad_pids(self) -> list[int]:
        """Returns the process ids of kirad in the node's namespace.

        These are the processes running the binary kirad was last started from (the
        binary may have any name), otherwise those whose command is `kirad`.
        """
        return self.select_kirad(netns.pids([self])[self.id])

    def kellyd_pids(self) -> list[int]:
        """Returns the process ids of kellyd in the node's namespace."""
        return self.select_kellyd(netns.pids([self])[self.id])

    def select_kirad(self, pids: list[int]) -> list[int]:
        """Returns the processes of kirad among the processes in the namespace."""
        return self._select(pids, self.__kirad_binary, "kirad")

    def select_dht(self, pids: list[int]) -> list[int]:
        """Returns the processes of kira-dht among the processes in the namespace."""
        return self._select(pids, self.__dht_binary, "kira-dht")

    def select_dns(self, pids: list[int]) -> list[int]:
        """Returns the processes of kira-dns among the processes in the namespace."""
        return self._select(pids, self.__dns_binary, "kira-dns")

    def select_kellyd(self, pids: list[int]) -> list[int]:
        """Returns the processes of kellyd among the processes in the namespace."""
        return self._select(pids, self.__kellyd_binary, "kellyd")

    @staticmethod
    def _select(
        pids: list[int], binary: pathlib.Path | None, command: str
    ) -> list[int]:
        selected = []
        for pid in pids:
            try:
                if binary is not None:
                    exe = os.readlink(f"/proc/{pid}/exe")
                    # the binary may have been replaced since it was started
                    matches = exe.removesuffix(" (deleted)") == str(binary)
                else:
                    comm = pathlib.Path(f"/proc/{pid}/comm").read_text().strip()
                    matches = comm == command
            except OSError:
                continue  # already terminated
            if matches:
                selected.append(pid)
        return selected

    def start_kellyd(self, binary: pathlib.Path, *args: str) -> Popen:
        """Starts kellyd in the node's namespace, connected to kirad's varlink
        interface."""
        env_vars = os.environ.copy()
        env_vars["NO_COLOR"] = "1"
        env_vars["RUST_LOG"] = env_vars.get("KELLY_LOG", "info")
        self.__kellyd_binary = binary.resolve()
        arg = " ".join(args)
        with open(self.logfile.with_name(f"{self:02}-kellyd.log"), "w") as f:
            return self.exec(
                f"'{binary}' --kirad '{self.KIRAD_VARLINK}' {arg} && exit",
                logfile=f,
                env_vars=env_vars,
            )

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
        """Returns if kirad answers on its varlink interface (`GetNodeId`)."""
        return self.kirad.node_id() is not None

    def is_down(self) -> bool:
        return not self.is_up()

    def dns_is_up(self) -> bool:
        """Returns if kira-dns answers the SOA query of its zone at `[::1]:53`."""
        query = dns.message.make_query(self.dns_zone, "SOA")
        # the socket stays in the namespace it was created in
        with self.entered():
            sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
        with sock:
            try:
                response = dns.query.udp(query, "::1", timeout=1, sock=sock)
            except (dns.exception.Timeout, OSError):
                return False
        return response.rcode() == dns.rcode.NOERROR

    def ping(
        self,
        destination_address: IPv6Address | str,
        preload: int = 1,
        packets: int = 5,
        verbose: int = 2,
        timeout: int = 1,
    ) -> bool:
        # overwrite ping to support timeout
        dst_addr = str(destination_address)
        if verbose not in [0, 1, 2]:
            raise ValueError(
                f"Verbose parameter value is {verbose}. It should be 0, 1 or 2."
            )

        if verbose == 2:  # noqa: PLR2004
            print()
            print(f"=== PING from {self.name} to {dst_addr} ===")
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
        self.__node_id = self.kirad.node_id()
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

    def _path_table_id(self) -> int | None:
        """
        Returns the id of the eBPF map with the PathIPs handled by this node
        (SRv6 forwarding) or None if it can't be determined.

        The map belongs to the eBPF program attached to the node's interfaces.
        """
        if self.__path_table_id is not None:
            return self.__path_table_id

        def bpftool(args: str) -> Any:
            p = self.exec(f"bpftool -j {args}", logfile=PIPE)
            stdout, _ = p.communicate()
            if p.returncode != 0:
                return None
            return json.loads(stdout.decode("utf-8"))

        attachments = bpftool("net show") or []
        prog_ids = {
            prog["prog_id"]
            for netns in attachments
            for prog in netns.get("tc", [])
            if prog.get("name") == EBPF_INGRESS_PROGRAM
        }
        for prog_id in prog_ids:
            prog = bpftool(f"prog show id {prog_id}") or {}
            for map_id in prog.get("map_ids", []):
                bpf_map = bpftool(f"map show id {map_id}") or {}
                if bpf_map.get("name") == EBPF_PATH_TABLE:
                    self.__path_table_id = map_id
                    return map_id
        return None

    def _next_ip_srv6(self, ip: PathIP) -> KiraIP | None:
        """Looks up the PathIP in the eBPF map of the SRv6 forwarding."""
        map_id = self._path_table_id()
        if map_id is None:
            logger.error(f"eBPF path table of node {self} not found")
            return None

        key = " ".join(f"{byte:02x}" for byte in ip.packed)
        p = self.exec(f"bpftool -j map lookup id {map_id} key hex {key}", logfile=PIPE)
        stdout, stderr = p.communicate()
        if p.returncode != 0:
            # usually the element doesn't exist
            error = (stdout + stderr).decode("utf-8").strip()
            logger.debug(f"{ip} unknown to node {self}: {error}")
            return None

        # value: kind (u32), outgoing PathIP
        value = bytes(int(byte, 16) for byte in json.loads(stdout)["value"])
        kind = int.from_bytes(value[:4], sys.byteorder)
        if kind == EBPF_ACTION_SWAP:
            return PathIP(IPv6Address(value[4:20]))
        if kind == EBPF_ACTION_END:
            # end of the path segment, like the translation to the own NodeIP with GRE
            return self.node_id.to_node_ip()

        logger.error(f"{ip} on node {self}: unknown action {kind}")
        return None

    @next_ip.register
    def next_ip_encap(self, ip: PathIP) -> KiraIP | None:
        """Determines the next KiraIP of an encapsulated packet (with PathIP)."""

        if forwarding_mode() == "srv6":
            return self._next_ip_srv6(ip)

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
            p = self.exec(cmd, logfile=PIPE)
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

        logger.error(f"Too many nested encapsulations on node {self}: {labels}")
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
            if self.link_local_owner is not None:
                return self.link_local_owner(gateway)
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

            return self.node_id.to_node_ip()

        # OPTION 4: Physical neighbor
        elif "dst" in result and IPv6Address(result["dst"]) == ip:
            assert ip in get_ip_prefixes().node_ip
            return NodeIP(ip)

        logger.error(f"Unexpected route for {ip} on node {self}: {result}")
        return None

    def paths_routing_table(self) -> Iterator[Path] | None:
        """Returns an iterator over all active routing table paths."""
        routing_table = self.kirad.routing_table()
        if routing_table is None:
            return None

        contacts = chain(
            (c for bucket in routing_table["buckets"] for c in bucket["contacts"]),
            routing_table["protected"],
        )
        for contact in contacts:
            if contact["path"]:
                yield Path(NodeID.fromhex(node_id) for node_id in contact["path"])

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

        view = self.kirad.vicinity_graph()
        if view is None:
            return None

        vicinity_graph = Graph()
        for node in view["nodes"]:
            node_id = NodeID.fromhex(node["id"])
            vicinity_graph.add_node(node_id)
            for neighbor in node["neighbors"]:
                vicinity_graph.add_edge(node_id, NodeID.fromhex(neighbor))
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

            if ulneighbor:
                # underlay neighbors don't need encapsulation routes
                if self.next_ip(dest_ip) is None:
                    yield NodeIDFwdEntry(dest)
                continue

            # one PathIP per path segment
            first, second = path.segments()
            expected = [segment.to_path_ip() for segment in (first, second) if segment]
            if self.encap_labels(dest_ip) != expected:
                yield NodeIDEncapEntry(dest, path)
            if self.next_hop(first.to_path_ip()) is None:
                yield PathIDFwdEntry(first)

    def __format__(self, fmt: str) -> str:
        return f"{self.name:{fmt}}"

    def __str__(self) -> str:
        return self.__format__("")

    def __eq__(self, other: Any) -> bool:
        return isinstance(other, KIRANode) and self.name == other.name

    def __hash__(self) -> int:
        return hash(self.name)
