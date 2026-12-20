"""kirad with point-to-point links that fail silently, compared with links that fail
with the carrier.

`link.down(silent=True)` keeps the carrier of both ends up and drops the frames (see
`KIRALink`), like a link over a switch or a medium that fails in between: kirad has no
carrier loss to react to and notices the failure only by the missing messages of the
neighbor. `link.down()` takes both ends down.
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
# with the carrier lost, kirad drops the neighbor at once
CARRIER_FAILURE_TIMEOUT = 5.0
SILENT_FAILURE_TIMEOUT = SILENT_FAILURE_GRACE_SECS + 10
STALE_NEIGHBOR_ROUTE = (
    "kirad derives the forwarding entries again on contact events and when an"
    " interface goes down, not when a neighbor is lost silently: the direct route to"
    " the lost neighbor stays unless a contact update replaces it"
)
MODES = pytest.mark.parametrize("silent", [False, True], ids=["carrier", "silent"])


@pytest.fixture
def triangle(kirad_small_k, topos_dir) -> KIRATest:
    test = KIRATest[str](topos_dir / TOPO, kirad_binary=kirad_small_k)
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    return test


def has_carrier(test: KIRATest, x: str, y: str) -> bool:
    node = test.topology.nodes[x]
    ifname = test.topology.links[x, y].id(node)
    out = node.ip("-j", "link", "show", "dev", ifname).stdout
    return "LOWER_UP" in json.loads(out)[0]["flags"]


def link_local(node, ifname: str) -> str:
    """The link-local address of the node's interface."""
    out = node.ip("-j", "-6", "address", "show", "dev", ifname, "scope", "link")
    infos = json.loads(out.stdout)[0]["addr_info"]
    return next(info["local"] for info in infos if "local" in info)


def lost_each_other(test: KIRATest, x: str, y: str) -> bool:
    a, b = test.topology.nodes[x], test.topology.nodes[y]
    return b.node_id.hex() not in neighbors(
        a, state=None
    ) and a.node_id.hex() not in neighbors(b, state=None)


@MODES
def test_link_down_and_up(triangle: KIRATest, silent: bool):
    """A link down drops the frames between its ends; silently, both keep the carrier.
    Up again, the frames pass.
    """
    link = triangle.topology.links["0", "1"]
    k0, k1 = triangle.topology.nodes["0"], triangle.topology.nodes["1"]
    ll_k1 = link_local(k1, link.id(k1))
    link.down(silent=silent)
    assert link.is_down()
    assert link.fails_silently() == silent
    assert has_carrier(triangle, "0", "1") == silent
    assert has_carrier(triangle, "1", "0") == silent
    assert not k0.ping(f"{ll_k1}%{link.id(k0)}", 1, 1, 0)

    link.up()
    assert link.is_up()
    assert has_carrier(triangle, "0", "1")
    assert wait_until(lambda: k0.ping(f"{ll_k1}%{link.id(k0)}", 1, 1, 0), 10)


@MODES
def test_link_failure(triangle: KIRATest, silent: bool, record_property):
    """The ends of a failed link lose each other as neighbors (at once with the
    carrier, after the stale check silently), reach each other over the third node,
    and are neighbors again once the link is repaired.
    """
    k0, k1 = triangle.topology.nodes["0"], triangle.topology.nodes["1"]
    link = triangle.topology.links["0", "1"]

    link.down(silent=silent)
    timeout = SILENT_FAILURE_TIMEOUT if silent else CARRIER_FAILURE_TIMEOUT
    detected = wait_until(lambda: lost_each_other(triangle, "0", "1"), timeout)
    record_property("detection_s", detected)
    assert detected is not None, f"neighbors still known after {timeout} s"
    rerouted = wait_until(lambda: k0.ping(k1.node_id.to_node_ip(), 1, 1, 0), 30)
    record_property("rerouted_after_detection_s", rerouted)
    assert rerouted is not None

    link.up()
    repaired = wait_until(lambda: knows_neighbors(triangle), timeout + 10)
    record_property("repair_s", repaired)
    assert repaired is not None


@MODES
def test_lost_neighbor_leaves_no_direct_route(
    triangle: KIRATest, silent: bool, request
):
    """Once a node lost a neighbor over a failed link, it doesn't route to it over
    that link anymore.
    """
    if silent:
        request.applymarker(
            pytest.mark.xfail(reason=STALE_NEIGHBOR_ROUTE, strict=False)
        )
    k0, k1 = triangle.topology.nodes["0"], triangle.topology.nodes["1"]
    link = triangle.topology.links["0", "1"]
    ifname = link.id(k0)

    link.down(silent=silent)
    timeout = SILENT_FAILURE_TIMEOUT if silent else CARRIER_FAILURE_TIMEOUT
    assert wait_until(lambda: lost_each_other(triangle, "0", "1"), timeout)
    assert wait_until(lambda: route_dev(k0, k1) != ifname, 10), (
        f"k0 still routes to k1 over the failed link {ifname}"
    )
