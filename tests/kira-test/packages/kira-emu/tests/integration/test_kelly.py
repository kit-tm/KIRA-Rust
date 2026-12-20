"""KeLLy topology discovery with kellyd running next to kirad."""

import logging
import random
import time

import pytest
from kira_emu.emulation.test import KIRATest
from segment_checks import failure_grace

logger = logging.getLogger(__name__)


@pytest.fixture(params=["kirad", "kirad_small_k"])
def kirad_binary(request):
    return request.getfixturevalue(request.param)


def _component(test: KIRATest, node) -> tuple[set[str], set[frozenset[str]]]:
    """The NodeIDs and links of the connected component of the node."""
    components = dict(test.topology.connected_components())
    members = {n for n in test.topology.nodes if components[n] == components[node]}
    ids = {n.node_id.hex() for n in members}
    links = set()
    for x, y in test.topology.edges():
        a, b = test.topology.nodes[x], test.topology.nodes[y]
        if a in members and b in members:
            links.add(frozenset((a.node_id.hex(), b.node_id.hex())))
    return ids, links


def _links(result: dict) -> set[frozenset[str]]:
    return {frozenset((link["a"], link["b"])) for link in result["links"]}


def _start(kirad_binary, kellyd, kira_topo, conn_helpers) -> KIRATest:
    test = KIRATest[str](kira_topo, kirad_binary=kirad_binary, kellyd_binary=kellyd)
    # 100 daemons with kellyd need more than a second to start on a loaded host
    conn_helpers.checkup_timeout(test, "kirad", timeout=10)
    conn_helpers.checkup_timeout(test, "kellyd", timeout=10)
    if not conn_helpers.converge(test):
        # KeLLy and key-based routing presume converged routing tables
        pytest.skip("KIRA's routing did not converge")
    # the link parameters spread within the discovery ranges
    time.sleep(2)
    return test


def test_kelly_discovers_topology(kirad_binary, kellyd, kira_topo, conn_helpers):
    test = _start(kirad_binary, kellyd, kira_topo, conn_helpers)
    node = random.choice(list(test.topology.nodes))
    ids, links = _component(test, node)

    # the routing tables may still change while the network converges
    for attempt in range(3):
        result = node.api.kelly_discover(completion=3)
        assert result is not None, "discovery failed"
        if set(result["nodes"]) == ids and _links(result) == links:
            break
        logger.info(f"discovery {attempt + 1} incomplete, repeating")
        time.sleep(3)
    stats = result["stats"]
    discovered = _links(result)
    logger.info(
        f"{node}: {len(result['nodes'])}/{len(ids)} nodes, "
        f"{len(discovered)}/{len(links)} links, "
        f"{stats['queried_nodes']} queried, {stats['iterations']} iterations, "
        f"{stats['calculated_links']} calculated"
    )

    assert result["all_nodes"], f"uncovered: {result['uncovered']}"
    assert set(result["nodes"]) == ids, "all nodes discovered"
    assert not discovered - links, f"wrong links: {discovered - links}"
    assert discovered == links, f"missing links: {links - discovered}"
    assert stats["queried_nodes"] < len(ids) or len(ids) <= 3


def test_kelly_monitors_link_changes(kellyd, kirad_small_k, kira_topo, conn_helpers):
    test = _start(kirad_small_k, kellyd, kira_topo, conn_helpers)
    nodes = list(test.topology.nodes)
    monitor = random.choice(nodes)
    result = monitor.api.kelly_discover(completion=3, monitor=True)
    assert result is not None, "discovery failed"
    assert result["monitoring"]["relays"] > 0

    # a link of the monitor's component that doesn't disconnect it
    components = dict(test.topology.connected_components())
    candidates = [
        (x, y)
        for x, y in test.topology.edges()
        if components[test.topology.nodes[x]] == components[monitor]
    ]
    x, y = random.choice(candidates)
    a, b = test.topology.nodes[x], test.topology.nodes[y]
    link = frozenset((a.node_id.hex(), b.node_id.hex()))
    assert link in _links(result)

    def wait_for(present: bool) -> bool:
        deadline = time.time() + 15 + failure_grace([test.topology.links.get(x, y)])
        while time.time() < deadline:
            topology = monitor.api.kelly_topology()
            if topology is not None and (link in _links(topology)) == present:
                return True
            time.sleep(0.5)
        return False

    test.topology.links.get(x, y).down()
    assert wait_for(False), f"monitor {monitor} still has the failed link {a}-{b}"
    test.topology.links.get(x, y).up()
    assert wait_for(True), f"monitor {monitor} misses the restored link {a}-{b}"
