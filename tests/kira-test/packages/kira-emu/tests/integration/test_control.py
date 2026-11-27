"""The local control interface of kirad on a Unix domain socket."""

import json
import random
import time

from kira_common.domain import NodeID, key_owner
from kira_emu.emulation.test import KIRATest

BITS = 112


def _covers_id_space(subnets: list[dict]) -> bool:
    """Whether the subnets don't overlap and cover all 112-bit identifiers."""
    blocks = sorted((int(s["prefix"], 16), 1 << (BITS - s["length"])) for s in subnets)
    next_id = 0
    for first, size in blocks:
        if first != next_id:
            return False
        next_id = first + size
    return next_id == 1 << BITS


def test_control_interface(kirad_small_k, kira_topo, conn_helpers, subtests):  # noqa: PLR0914, PLR0915
    test = KIRATest[str](kira_topo, kirad_binary=kirad_small_k)
    conn_helpers.checkup_timeout(test, timeout=1)
    conn_helpers.retry_sweep(test, conn_helpers.ping_check, test_msg="ping")

    nodes = list(test.topology.nodes)
    by_id = {node.node_id.hex(): node for node in nodes}
    components = dict(test.topology.connected_components())

    for node in nodes:
        with subtests.test(msg="node_info", node=str(node)):
            info = node.control({"request": "node_info"})
            assert info["response"] == "node_info"
            assert info["node_id"] == node.node_id.hex()
            assert info["bucket_size"] == 3
            assert info["key_ip_prefix"] == "fcbb::/16"

        with subtests.test(msg="routing_table", node=str(node)):
            table = node.control({"request": "routing_table"})
            assert table["response"] == "routing_table", table
            assert table["root"] == node.node_id.hex()
            ranges = [r for bucket in table["buckets"] for r in bucket["ranges"]]
            assert _covers_id_space(ranges), ranges
            contacts = [c for b in table["buckets"] for c in b["contacts"]]
            contacts += table["protected"]
            for contact in contacts:
                assert contact["id"] in by_id, f"unknown contact {contact['id']}"
                if contact["valid"]:
                    assert contact["path"][-1] == contact["id"]
                    # every hop of the path is a link of the topology
                    hops = [node, *(by_id[hop] for hop in contact["path"])]
                    for a, b in zip(hops, hops[1:], strict=False):
                        assert test.topology.links.get(
                            test.topology.tid(a), test.topology.tid(b)
                        ), f"path of {contact['id']} uses missing link {a}-{b}"
            for bucket in table["buckets"][:-1]:
                if not bucket["full"]:
                    # all nodes of the range are known in a converged network
                    (subnet,) = bucket["ranges"]
                    prefix, length = int(subnet["prefix"], 16), subnet["length"]
                    in_range = {
                        n.node_id.hex()
                        for n in nodes
                        if components[n] == components[node]
                        and int(n.node_id.hex(), 16) >> (BITS - length)
                        == prefix >> (BITS - length)
                    }
                    known = {c["id"] for c in contacts}
                    assert in_range <= known, f"bucket {bucket['index']} incomplete"

        with subtests.test(msg="underlay_neighbors", node=str(node)):
            response = node.control({"request": "underlay_neighbors"})
            expected = {
                test.topology.nodes[neighbor].node_id.hex()
                for neighbor in test.topology.topology.neighbors(
                    test.topology.tid(node)
                )
            }
            assert set(response["neighbors"]) == expected

    # following the key routes of the nodes leads to the owner
    for _ in range(30):
        key = NodeID.random()
        source = random.choice(nodes)
        reachable = [n.node_id for n in nodes if components[n] == components[source]]
        owner = by_id[key_owner(key, reachable).hex()]
        with subtests.test(msg="key_route", key=key.hex(), source=str(source)):
            current = source
            for _ in range(2 * BITS):
                route = current.control({"request": "key_route", "key": key.hex()})
                assert route["target"] in {"local", "via"}, route
                if route["target"] == "local":
                    break
                current = by_id[route["contact"]]
            assert current == owner

    # a subscriber learns about a failing link
    a, b = next(iter(test.topology.edges()))
    node = test.topology.nodes[a]
    events = node.subscribe()
    with events.makefile("rb") as lines:
        assert json.loads(lines.readline()) == {"response": "subscribed"}
        test.topology.links.get(a, b).down()
        deadline = time.time() + 10
        seen = []
        while time.time() < deadline:
            event = json.loads(lines.readline())
            seen.append(event["event"])
            if event["event"] == "underlay_changed":
                break
        assert "underlay_changed" in seen, seen
    events.close()
