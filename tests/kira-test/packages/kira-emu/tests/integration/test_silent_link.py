"""kirad with point-to-point links that fail silently.

A silent failure keeps the carrier of both ends up and drops the frames (see
`KIRALink`), like a link over a switch or a medium that fails in between. kirad has no
carrier loss to react to and notices the failure only by the missing messages of the
neighbor. The whole suite runs with such links with `KIRA_SILENT_LINKS=1`.
"""

import json

import pytest
from kira_emu.emulation.test import KIRATest
from segment_checks import (
    SILENT_FAILURE_GRACE_SECS,
    knows_neighbors,
    neighbors,
    route_dev,
    wait_until,
)

TOPO = "triangle.gml"
STALE_NEIGHBOR_ROUTE = (
    "kirad derives the forwarding entries again on contact events and when an"
    " interface goes down, not when a neighbor is lost silently: the direct route to"
    " the lost neighbor stays"
)


@pytest.fixture
def triangle(kirad_small_k, topos_dir) -> KIRATest:
    test = KIRATest[str](
        topos_dir / TOPO, kirad_binary=kirad_small_k, silent_links=True
    )
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    return test


def has_carrier(test: KIRATest, x: str, y: str) -> bool:
    node = test.topology.nodes[x]
    ifname = test.topology.links[x, y].id(node)
    out = node.ip("-j", "link", "show", "dev", ifname).stdout
    return "LOWER_UP" in json.loads(out)[0]["flags"]


def test_silent_link_failure(triangle: KIRATest, record_property):
    """The ends of a silently failed link keep their carrier, lose each other as
    neighbors after the stale check, and reach each other over the third node; once
    repaired, they are neighbors again.
    """
    k0, k1 = triangle.topology.nodes["0"], triangle.topology.nodes["1"]
    link = triangle.topology.links["0", "1"]
    assert link.fails_silently()

    link.down()
    assert has_carrier(triangle, "0", "1")
    assert has_carrier(triangle, "1", "0")
    # the route still leads over the failed link, whose frames are dropped
    assert not k0.ping(k1.node_id.to_node_ip(), 1, 1, 0)
    detected = wait_until(
        lambda: (
            k1.node_id.hex() not in neighbors(k0, state=None)
            and k0.node_id.hex() not in neighbors(k1, state=None)
        ),
        SILENT_FAILURE_GRACE_SECS + 10,
    )
    record_property("detection_s", detected)
    assert detected is not None
    rerouted = wait_until(lambda: k0.ping(k1.node_id.to_node_ip(), 1, 1, 0), 30)
    record_property("rerouted_after_detection_s", rerouted)
    assert rerouted is not None

    link.up()
    repaired = wait_until(
        lambda: knows_neighbors(triangle), SILENT_FAILURE_GRACE_SECS + 10
    )
    record_property("repair_s", repaired)
    assert repaired is not None


@pytest.mark.xfail(reason=STALE_NEIGHBOR_ROUTE, strict=False)
def test_lost_neighbor_leaves_no_direct_route(triangle: KIRATest):
    """Once a node lost a neighbor over a silently failed link, it doesn't route to it
    over that link anymore.
    """
    k0, k1 = triangle.topology.nodes["0"], triangle.topology.nodes["1"]
    link = triangle.topology.links["0", "1"]
    link.down()
    assert wait_until(
        lambda: k1.node_id.hex() not in neighbors(k0, state=None),
        SILENT_FAILURE_GRACE_SECS + 10,
    )
    assert wait_until(lambda: route_dev(k0, k1) != link.id(k0), 10), (
        f"k0 still routes to k1 over the failed link {link.id(k0)}"
    )
