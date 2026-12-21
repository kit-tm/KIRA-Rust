"""kirad with nodes connected by several links at once.

`tests/topos/multilink.gml` has every kind of parallel link:

- k0 = k1: two point-to-point links (veth pairs)
- k1 - k2: a point-to-point link and segment s0
- k2 - k3: segments s0 and s1
- k3 - k4, k4 - k5: k4 has two ports in the segment of s2 and s3 (joined by a trunk)

kirad needn't use the links at once (no ECMP). It has to keep a stable route to the
neighbor over one of them, without flapping between them, and fall back to another
one when that link fails.

Known problems (kirad keeps one link per neighbor, `HashMap<NodeId, ULNID>`):

- NEIGHBOR_STUCK_TENTATIVE: when the two nodes store different links for each other,
  every `ULNDiscRsp` arrives over the "wrong" link and is rejected ("Not confirming
  neighbor ... it is known at ulnid ..."), so one node keeps the other tentative.
- SILENT_FAILOVER: `last_seen` of a neighbor is refreshed by messages over any link,
  so the hellos over the remaining links hide the failure of the stored link when
  the carrier stays up (a segment): the route stays on the dead link for minutes.
"""

import logging
import time

import pytest
from kira_emu.emulation.test import KIRATest
from kira_emu.expected import Link, SegmentConnection
from segment_checks import (
    knows_neighbors,
    neighbors,
    route_changes,
    route_dev,
    wait_until,
)

logger = logging.getLogger(__name__)

TOPO = "multilink.gml"
# routes sampled in a quiet network to detect flapping
STABLE_WINDOW = 20.0
CONVERGENCE_TIMEOUT = 30.0
FAILOVER_TIMEOUT = 60.0
PAIRS = ["k0-k1", "k1-k2", "k2-k3", "k3-k4", "k4-k5"]

NEIGHBOR_STUCK_TENTATIVE = (
    "kirad keeps one link per neighbor and rejects the confirmation over another"
    " link, so a neighbor may stay tentative on one side"
)
SILENT_FAILOVER = (
    "messages over the other links keep the neighbor alive, so kirad doesn't notice"
    " that the link it uses failed without losing the carrier"
)


def start(kirad, topos_dir) -> tuple[KIRATest, float | None]:
    test = KIRATest[str](topos_dir / TOPO, kirad_binary=kirad)
    return test, wait_until(lambda: knows_neighbors(test), CONVERGENCE_TIMEOUT)


@pytest.fixture
def multilink(kirad_small_k, topos_dir) -> KIRATest:
    """The emulation of multilink.gml once all nodes know their neighbors.

    Starts again if they don't (see NEIGHBOR_STUCK_TENTATIVE, which
    `test_parallel_links_converge` checks), so the other tests check their subject.
    """
    for attempt in range(3):
        test, converged = start(kirad_small_k, topos_dir)
        if converged is not None:
            return test
        logger.warning(f"multilink.gml didn't converge (attempt {attempt + 1})")
        test.close()
    pytest.fail("multilink.gml didn't converge in 3 attempts")


def bundles(test: KIRATest) -> list[tuple[str, str, Link]]:
    return [
        (x, y, link) for x, y, link in test.logical.links() if len(link.connections) > 1
    ]


def underlay_seq_nrs(test: KIRATest) -> dict[str, int | None]:
    tables = {str(n): n.kirad.underlay_neighbor_table() for n in test.topology.nodes}
    return {n: None if t is None else t["state_seq_nr"] for n, t in tables.items()}


def underlay_states(test: KIRATest) -> dict[str, list]:
    return {
        str(n): sorted(
            (x["id"][:6], x["interface_id"], x["state"])
            for x in (n.kirad.underlay_neighbor_table() or {}).get("neighbors", [])
        )
        for n in test.topology.nodes
    }


def test_every_kind_of_parallel_link_is_emulated(multilink: KIRATest):
    kinds = {
        (x, y): sorted(type(c).__name__ for c in bundle.connections)
        for x, y, bundle in bundles(multilink)
    }
    assert kinds == {
        ("k0", "k1"): ["CableConnection", "CableConnection"],
        ("k1", "k2"): ["CableConnection", "SegmentConnection"],
        ("k2", "k3"): ["SegmentConnection", "SegmentConnection"],
        ("k3", "k4"): ["SegmentConnection", "SegmentConnection"],
        ("k4", "k5"): ["SegmentConnection", "SegmentConnection"],
    }


@pytest.mark.xfail(reason=NEIGHBOR_STUCK_TENTATIVE, strict=False)
def test_parallel_links_converge(kirad_small_k, topos_dir, record_property):
    """Every start of the topology converges: neighbors over parallel links become
    bidirectional on both sides.
    """
    stuck = []
    for run in range(8):
        test, converged = start(kirad_small_k, topos_dir)
        if converged is None:
            stuck.append(underlay_states(test))
            logger.warning(f"start {run} didn't converge: {stuck[-1]}")
        test.close()
    record_property("stuck_starts", len(stuck))
    assert not stuck, f"{len(stuck)} of 8 starts didn't converge: {stuck}"


def test_routes_over_parallel_links_are_stable(
    multilink: KIRATest, conn_helpers, record_property
):
    """Once converged, the route to a neighbor over parallel links stays on one link,
    and the underlay neighbor tables don't change.
    """
    conn_helpers.retry_sweep(multilink, conn_helpers.ping_check, test_msg="ping")
    nodes = multilink.topology.nodes
    pairs = []
    for x, y, _ in bundles(multilink):
        pairs += [(nodes[x], nodes[y]), (nodes[y], nodes[x])]

    before = underlay_seq_nrs(multilink)
    changed = route_changes(pairs, STABLE_WINDOW)
    after = underlay_seq_nrs(multilink)
    record_property("flapping_routes", len(changed))
    assert not changed, f"routes changed in a quiet network: {changed}"
    assert before == after, "underlay neighbor tables changed in a quiet network"


@pytest.mark.parametrize("pair", PAIRS)
def test_failover_of_the_link_in_use(
    multilink: KIRATest, pair, record_property, request
):
    """Failing the link a node routes over to its neighbor moves the route to another
    link of the bundle within FAILOVER_TIMEOUT, where it stays, also once the link is
    repaired. A point-to-point link fails with the carrier, a segment silently.
    """
    x, y = pair.split("-")
    a, b = multilink.topology.nodes[x], multilink.topology.nodes[y]
    bundle = multilink.logical.link(x, y)
    assert len(bundle.connections) > 1
    used = route_dev(a, b)
    link = next(c for c in bundle.connections if c.id(a) == used)
    if isinstance(link, SegmentConnection):
        request.applymarker(pytest.mark.xfail(reason=SILENT_FAILOVER, strict=False))
    record_property("failed_link", str(link))

    link.down()
    took = wait_until(
        lambda: (
            a.ping(b.node_id.to_node_ip(), 1, 1, 0)
            and b.ping(a.node_id.to_node_ip(), 1, 1, 0)
        ),
        FAILOVER_TIMEOUT,
    )
    record_property("failover_s", took)
    assert took is not None, (
        f"{a} and {b} not connected after failing {link}: {underlay_states(multilink)}"
    )
    changed = route_changes([(a, b), (b, a)], STABLE_WINDOW / 2)
    assert not changed, f"routes changed after the failover: {changed}"

    link.up()
    # the route may move back to the repaired link once, then has to stay
    time.sleep(5)
    changed = route_changes([(a, b), (b, a)], STABLE_WINDOW / 2)
    assert not changed, f"routes changed after the repair: {changed}"


def test_failing_all_parallel_links(multilink: KIRATest):
    """Without any of their links, two nodes aren't neighbors anymore."""
    a, b = multilink.topology.nodes["k0"], multilink.topology.nodes["k1"]
    multilink.logical.link("k0", "k1").down()
    assert wait_until(
        lambda: (
            b.node_id.hex() not in neighbors(a, state=None)
            and a.node_id.hex() not in neighbors(b, state=None)
        ),
        FAILOVER_TIMEOUT,
    )
