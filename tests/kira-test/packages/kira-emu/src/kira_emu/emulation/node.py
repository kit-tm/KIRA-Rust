from __future__ import annotations

import base64
import contextlib
import json
import logging
import os
import pathlib
import re
import shutil
import signal
import socket
import sys
import time
from collections.abc import Iterator
from dataclasses import dataclass
from functools import cache, cached_property, singledispatchmethod
from ipaddress import (
    AddressValueError,
    IPv6Address,
    IPv6Network,
)
from itertools import chain
from subprocess import PIPE, Popen, TimeoutExpired, run
from typing import Any
from urllib.parse import urlencode

import networkx as nx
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


def control_request(sock: socket.socket, request: dict) -> dict:
    """Sends a request on an open connection to the control socket of kirad.

    Returns the response, i.e. the next JSON line.
    """
    sock.sendall(json.dumps(request).encode() + b"\n")
    line = bytearray()
    while not line.endswith(b"\n"):
        chunk = sock.recv(1)
        if not chunk:
            raise ConnectionError("control connection closed")
        line += chunk
    return json.loads(line)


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

    def store(self, key: str, data: str) -> str | None:
        path = "dht/store"
        return self.call(path, {"key": key}, data)

    def fetch(self, key: str) -> list[str]:
        path = "dht/fetch"
        res = self.call(path, {"key": key})
        if res is None:
            return []

        # decode
        try:
            res = json.loads(res)
        except json.decoder.JSONDecodeError:
            return []
        return [base64.b64decode(value).decode("utf-8") for value in res]

    def routing_table(self) -> str | None:
        path = "_dev/routing-table"
        return self.call(path)

    def uln_table(self) -> str | None:
        path = "_dev/uln-table"
        return self.call(path)

    def vicinity_graph(self) -> str | None:
        path = "_dev/vicinity-graph"
        return self.call(path)

    def local_hashtable(self) -> str | None:
        path = "dht/_dev/local-hashtable"
        return self.call(path)

    def kelly(
        self,
        path: str,
        params: dict[str, str] | None = None,
        post: bool = False,
        port: int = 8081,
    ) -> dict | None:
        """Calls the REST API of kellyd and returns the decoded JSON response."""
        url = f"localhost:{port}/kelly/{path}"
        if params:
            url += "?" + urlencode(params)
        method = "-X POST " if post else ""
        p = self.node.exec(f"curl -sf --max-time 120 {method}'{url}'", logfile=PIPE)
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

    def node_id(self) -> NodeID | None:
        path = "node-id"
        res = self.call(path)
        if res is None:
            return None
        res = json.loads(res)
        return NodeID.fromhex(res.get("node-id"))


class KIRANode(Namespace):
    """An emulated node: kirad in a network namespace of its own."""

    ENV_LOG_PATH = "KIRAD_LOG_PATH"
    # directory for the message statistics of kirad (`<node>.json`, see kira_emu.stats)
    ENV_STATS_DIR = "KIRA_STATS_DIR"
    DNS_ZONE = "kira.internal"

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
        # whether kirad routes packets to KeyIPs (key-based routing)
        self.key_routing = True
        self.__node_id: NodeID | None = None
        self.__path_table_id: int | None = None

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
        """The DNS label kirad registers for this node (derived from its name)."""
        label = re.sub(r"[^a-z0-9-]", "-", self.name.lower()).strip("-")[:63]
        return label or "node"

    @property
    def fqdn(self) -> str:
        """The name other nodes resolve this node with, e.g. `k11.kira.internal`."""
        return f"{self.dns_name}.{self.DNS_ZONE}"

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
    def logfile(self) -> pathlib.Path:
        raw_log_path = os.environ.get(self.ENV_LOG_PATH)
        if raw_log_path is None:
            log_path = pathlib.Path("log").resolve()
        else:
            log_path = pathlib.Path(raw_log_path).resolve()
        log_path.mkdir(parents=True, exist_ok=True)
        return log_path / f"{self:02}.log"

    def start(
        self,
        binary: pathlib.Path,
        *args: str,
        wrapper: str | None = None,
        append: bool = False,
    ) -> Popen:
        """Starts kirad in the node's namespace.

        With `append`, the log file is continued (e.g., on a restart) instead of truncated.
        """
        env_vars = os.environ.copy()
        env_vars["RUST_LOG_STYLE"] = "never"
        env_vars["NO_COLOR"] = "1"
        env_vars["RUST_LOG"] = env_vars.get("RUST_LOG", "info")
        env_vars["RUST_BACKTRACE"] = "1"
        # message statistics of kirad (STATS_INTERVAL is passed through as well)
        stats_dir = env_vars.get(self.ENV_STATS_DIR)
        if stats_dir:
            stats_path = pathlib.Path(stats_dir).resolve()
            stats_path.mkdir(parents=True, exist_ok=True)
            env_vars["BENCH_PATH"] = str(stats_path / f"{self:02}.json")
        # an environment variable, which older daemons without control interface ignore
        env_vars["KIRAD_CONTROL_SOCKET"] = str(self.control_socket)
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

    @property
    def control_socket(self) -> pathlib.Path:
        """Path of the Unix domain socket of kirad's local control interface."""
        return self.logfile.with_suffix(".sock")

    def control(self, request: dict, timeout: float = 5.0) -> dict:
        """Sends a request to the control interface of kirad, returns the response."""
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(timeout)
            sock.connect(str(self.control_socket))
            sock.sendall(json.dumps(request).encode() + b"\n")
            with sock.makefile("rb") as lines:
                return json.loads(lines.readline())

    def subscribe(self, timeout: float = 5.0) -> socket.socket:
        """Subscribes to changes of kirad's routing state.

        Returns the connected socket, from which events can be read line by line.
        """
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        sock.connect(str(self.control_socket))
        sock.sendall(b'{"request":"subscribe"}\n')
        return sock

    def register_name(
        self, name: str, timeout: float = 5.0
    ) -> tuple[socket.socket, dict]:
        """Registers the NodeIP of the node under the name, e.g. a service name.

        Returns the connected socket and the response of kirad. kirad refreshes the
        registration in the DHT until the socket is closed.
        """
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        sock.connect(str(self.control_socket))
        try:
            response = control_request(sock, {"request": "register_name", "name": name})
        except BaseException:
            sock.close()
            raise
        return sock, response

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
        """Starts kellyd in the node's namespace, connected to the socket of kirad."""
        env_vars = os.environ.copy()
        env_vars["NO_COLOR"] = "1"
        env_vars["RUST_LOG"] = env_vars.get("KELLY_LOG", "info")
        self.__kellyd_binary = binary.resolve()
        arg = " ".join(args)
        with open(self.logfile.with_name(f"{self:02}-kellyd.log"), "w") as f:
            return self.exec(
                f"'{binary}' --control-socket '{self.control_socket}' {arg} && exit",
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
                try:
                    os.kill(pid, sig)
                except ProcessLookupError:
                    pass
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
