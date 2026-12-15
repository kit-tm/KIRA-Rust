"""Key-based routing in the data plane: packets to KeyIPs reach the owner of the key."""

import json
import logging
import random
import time
from collections import defaultdict
from ipaddress import IPv6Network
from pathlib import Path
from subprocess import PIPE

import pytest
from kira_common.domain import KeyIP, NodeID, get_ip_prefixes, key_owner
from kira_emu.emulation.node import KIRANode
from kira_emu.emulation.test import KIRATest

logger = logging.getLogger(__name__)

PORT = 5999
ATTEMPTS = 3

# Receives UDP datagrams on all addresses of the node (including local KeyIP routes)
# and appends their payloads to a file until the stop file exists.
RECEIVER = """
import os, socket, sys
port, out, stop = int(sys.argv[1]), sys.argv[2], sys.argv[3]
sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
sock.bind(("::", port))
sock.settimeout(0.1)
with open(out, "a", buffering=1) as f:
    while not os.path.exists(stop):
        try:
            data, _ = sock.recvfrom(256)
        except TimeoutError:
            continue
        f.write(data.decode() + "\\n")
"""

# Sends each payload (an address followed by a tag) to its address twice.
SENDER = """
import socket, sys, time
port = int(sys.argv[1])
sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
for _ in range(2):
    for payload in sys.argv[2:]:
        address = payload.split()[0]
        try:
            sock.sendto(payload.encode(), (address, port))
        except OSError:
            pass  # no route: the packet is dropped
    time.sleep(0.05)
"""


class Receivers:
    """UDP receivers on all nodes of the test."""

    def __init__(self, test: KIRATest, directory: Path) -> None:
        self.directory = directory
        self.stop_file = directory / "stop"
        receiver = directory / "receiver.py"
        receiver.write_text(RECEIVER)
        self.sender = directory / "sender.py"
        self.sender.write_text(SENDER)
        self.processes = []
        self.files: dict[KIRANode, Path] = {}
        for node in test.topology.nodes:
            out = directory / f"received-{node}.txt"
            out.touch()
            self.files[node] = out
            self.processes.append(
                node.exec(f"python3 -I '{receiver}' {PORT} '{out}' '{self.stop_file}'")
            )
        # let the sockets be bound
        time.sleep(0.5)

    def send(self, source: KIRANode, payloads: list[str]) -> None:
        args = " ".join(f"'{payload}'" for payload in payloads)
        process = source.exec(f"python3 -I '{self.sender}' {PORT} {args}")
        process.wait(timeout=30)

    def received(self) -> dict[str, set[KIRANode]]:
        """The nodes which received each payload."""
        receivers = defaultdict(set)
        for node, file in self.files.items():
            for line in file.read_text().splitlines():
                receivers[line].add(node)
        return receivers

    def stop(self) -> None:
        self.stop_file.touch()
        for process in self.processes:
            try:
                process.wait(timeout=5)
            except Exception:  # noqa: BLE001
                process.kill()


def _keys(node_ids: list[NodeID], count: int) -> list[bytes]:
    """Random keys and keys at and next to existing NodeIDs."""
    keys = [NodeID.random() for _ in range(count)]
    for node_id in node_ids:
        keys.append(node_id)
        value = int.from_bytes(node_id) ^ random.randrange(1, 256)
        keys.append(value.to_bytes(NodeID.LENGTH))
    return keys


@pytest.fixture(params=["kirad", "kirad_small_k"])
def kirad_binary(request) -> Path:
    return request.getfixturevalue(request.param)


def test_kbr_delivers_to_key_owner(  # noqa: PLR0914
    kirad_binary, kira_topo, conn_helpers, subtests, tmp_path
):
    test = KIRATest[str](kira_topo, kirad_binary=kirad_binary)
    conn_helpers.checkup_timeout(test, "kirad", timeout=1)
    if not conn_helpers.converge(test):
        # KeLLy and key-based routing presume converged routing tables
        pytest.skip("KIRA's routing did not converge")

    nodes = list(test.topology.nodes)
    components = dict(test.topology.connected_components())
    by_id = {node.node_id: node for node in nodes}
    receivers = Receivers(test, tmp_path)
    try:
        keys = _keys(list(by_id), count=50)
        # the owner within the connected component of each source
        pending: dict[bytes, tuple[KIRANode, KIRANode]] = {}
        for key in keys:
            source = random.choice(nodes)
            reachable = [
                n.node_id for n in nodes if components[n] == components[source]
            ]
            pending[key] = (source, by_id[key_owner(key, reachable)])

        misdelivered: dict[bytes, set[KIRANode]] = {}
        for attempt in range(ATTEMPTS):
            payloads: dict[KIRANode, list[str]] = defaultdict(list)
            for key, (source, _) in pending.items():
                payloads[source].append(f"{KeyIP.of(key)} {attempt}")
            for source, batch in payloads.items():
                receivers.send(source, batch)
            time.sleep(0.5)

            received = receivers.received()
            misdelivered = {}
            for key, (_, owner) in list(pending.items()):
                got = received.get(f"{KeyIP.of(key)} {attempt}", set())
                if got == {owner}:
                    del pending[key]
                else:
                    misdelivered[key] = got
            if not pending:
                break
            logger.info(f"{len(pending)} keys not delivered to their owner, retrying")
            time.sleep(2)

        for key, (source, owner) in pending.items():
            with subtests.test(msg="key", key=key.hex(), source=str(source)):
                assert misdelivered[key] == {owner}, (
                    f"key {key.hex()} from {source} reached "
                    f"{sorted(map(str, misdelivered[key]))} instead of owner {owner}"
                )
        assert not pending, f"{len(pending)} of {len(keys)} keys missed their owner"

        # exact routing: NodeIPs of not existing nodes are never delivered
        absent = [NodeID.random() for _ in range(10)]
        source = random.choice(nodes)
        receivers.send(source, [f"{node_id.to_node_ip()} exact" for node_id in absent])
        time.sleep(0.5)
        received = receivers.received()
        for node_id in absent:
            assert f"{node_id.to_node_ip()} exact" not in received, (
                f"packet to absent node {node_id.hex()} was delivered"
            )
    finally:
        receivers.stop()


def _key_routes(node: KIRANode) -> list[dict]:
    """The routes of the node into the KeyIP prefix, in all tables (local ones too)."""
    process = node.exec("ip -6 -j route show table all", logfile=PIPE)
    stdout, _ = process.communicate()
    assert process.returncode == 0, f"listing the routes of {node} failed"
    key_ip = get_ip_prefixes().key_ip
    routes = []
    for route in json.loads(stdout):
        dst = route.get("dst", "")
        if dst in ("default", "") or "multicast" in route.get("type", ""):
            continue
        if IPv6Network(dst, strict=False).subnet_of(key_ip):
            routes.append(route)
    return routes


def test_no_key_routing_installs_no_key_routes(kirad, kira_topo, conn_helpers):
    test = KIRATest[str](kira_topo, kirad_binary=kirad, key_routing=False)
    conn_helpers.checkup_timeout(test, "kirad", timeout=1)
    if not conn_helpers.converge(test):
        pytest.skip("KIRA's routing did not converge")
    for node in test.topology.nodes:
        assert _key_routes(node) == [], f"{node} has key routes"
        # NodeIPs are still routed
        assert node.exec("ip -6 -j route show", logfile=PIPE).communicate()[0]


def test_kellyd_enables_key_routing(kirad, kellyd, kira_topo, conn_helpers):
    test = KIRATest[str](
        kira_topo, kirad_binary=kirad, kellyd_binary=kellyd, key_routing=False
    )
    assert test.key_routing
    conn_helpers.checkup_timeout(test, "kirad", timeout=1)
    if not conn_helpers.converge(test):
        pytest.skip("KIRA's routing did not converge")
    # every node owns some keys at least: its own NodeID
    for node in test.topology.nodes:
        assert _key_routes(node), f"{node} has no key routes"
