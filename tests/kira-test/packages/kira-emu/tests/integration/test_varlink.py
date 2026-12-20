"""The routing state of kirad via its northbound varlink interface, as read by kellyd
and diagnostics: node info, routing table, underlay neighbors, key routes and the
notifications of MonitorRoutingTable."""

import random
import time

from kira_common.domain import NodeID, key_owner
from kira_emu.emulation.test import KIRATest
from segment_checks import failure_grace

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


def _missing_contacts(node, table: dict, nodes: list, components: dict) -> dict:
    """The nodes missing from the buckets of `table` that aren't full, by bucket index.

    kirad refreshes these buckets until they hold all nodes of their range.
    """
    known = {c["id"] for b in table["buckets"] for c in b["contacts"]}
    known |= {c["id"] for c in table["protected"]}
    missing = {}
    for bucket in table["buckets"][:-1]:
        if bucket["full"]:
            continue
        (subnet,) = bucket["ranges"]
        prefix, length = int(subnet["prefix"], 16), subnet["length"]
        in_range = {
            n.node_id.hex()
            for n in nodes
            if components[n] == components[node]
            and int(n.node_id.hex(), 16) >> (BITS - length) == prefix >> (BITS - length)
        }
        if in_range - known:
            missing[bucket["index"]] = in_range - known
    return missing


def _wait_for_complete_buckets(nodes: list, components: dict, timeout: float) -> None:
    """Waits until the buckets of all nodes that aren't full are complete."""
    deadline = time.monotonic() + timeout
    pending = list(nodes)
    while pending and time.monotonic() < deadline:
        pending = [
            node
            for node in pending
            if (table := node.kirad.routing_table()) is None
            or _missing_contacts(node, table, nodes, components)
        ]
        if pending:
            time.sleep(1)


def test_control_interface(kirad_small_k, kira_topo, conn_helpers, subtests):  # noqa: PLR0914, PLR0915
    test = KIRATest[str](kira_topo, kirad_binary=kirad_small_k)
    conn_helpers.checkup_timeout(test, "kirad", timeout=1)
    # underlay neighbors are discovered once DAD finished, like in the other tests
    conn_helpers.converge(test)
    conn_helpers.retry_sweep(test, conn_helpers.ping_check, test_msg="ping")

    nodes = list(test.topology.nodes)
    by_id = {node.node_id.hex(): node for node in nodes}
    components = dict(test.topology.connected_components())
    # the bucket refreshes need a few exploration rounds to find all nodes
    _wait_for_complete_buckets(nodes, components, timeout=60)

    for node in nodes:
        with subtests.test(msg="node_info", node=str(node)):
            info = node.kirad.node_info()
            assert info is not None
            assert info["node_id"] == node.node_id.hex()
            assert info["key_ip_prefix"] == "fcbb::/16"
            assert info["key_routing"]

        with subtests.test(msg="routing_table", node=str(node)):
            table = node.kirad.routing_table()
            assert table is not None
            assert table["root"] == node.node_id.hex()
            assert table["bucket_size"] == 3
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
            # buckets that aren't full hold all nodes of their range once converged
            missing = _missing_contacts(node, table, nodes, components)
            assert not missing, f"buckets incomplete: {missing}"

        with subtests.test(msg="underlay_neighbors", node=str(node)):
            response = node.kirad.underlay_neighbor_table(state="bidirectional")
            assert response is not None
            expected = {
                test.topology.nodes[neighbor].node_id.hex()
                for neighbor in test.topology.topology.neighbors(
                    test.topology.tid(node)
                )
            }
            assert {n["id"] for n in response["neighbors"]} == expected

    # following the key routes of the nodes leads to the owner
    for _ in range(30):
        key = NodeID.random()
        source = random.choice(nodes)
        reachable = [n.node_id for n in nodes if components[n] == components[source]]
        owner = by_id[key_owner(key, reachable).hex()]
        with subtests.test(msg="key_route", key=key.hex(), source=str(source)):
            current = source
            for _ in range(2 * BITS):
                route = current.kirad.key_route(key)
                assert route is not None
                assert route["target"] in {"local", "via"}, route
                if route["target"] == "local":
                    break
                current = by_id[route["contact"]]
            assert current == owner

    # a subscriber learns about a failing link
    a, b = next(iter(test.topology.edges()))
    node = test.topology.nodes[a]
    neighbor = test.topology.nodes[b].node_id.hex()

    def bidirectional(notification: dict) -> set[str]:
        table = notification["underlay_neighbor_table"]
        return {n["id"] for n in table["neighbors"] if n["state"] == "bidirectional"}

    link = test.topology.links.get(a, b)
    with node.kirad.monitor(
        underlay=True, timeout=10 + failure_grace([link])
    ) as notifications:
        assert neighbor in bidirectional(next(notifications))
        link.down()
        # raises TimeoutError if no notification arrives in time
        for notification in notifications:
            if neighbor not in bidirectional(notification):
                break
