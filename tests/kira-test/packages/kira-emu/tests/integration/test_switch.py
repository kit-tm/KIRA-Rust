"""kirad on switched segments: several nodes behind one "physical" link.

The topologies (`SEGMENT_TOPOS` and the ones named by the tests) have L2 switches (see
`kira_emu.domain.segments`); the generic tests run on them as well (`KIRA_TOPOS`).
These tests check what is special about segments: a node has several neighbors on one
interface, frames to one neighbor reach the switch shared with others, and most
failures leave the carrier of the remaining nodes up.
"""

import json
import logging
import subprocess
import time
from pathlib import Path

import pytest
from kira_emu.domain.segments import SegmentPath
from kira_emu.emulation.switch import capture
from kira_emu.emulation.test import KIRATest
from segment_checks import (
    expected_neighbors,
    ifindex,
    knows_neighbors,
    neighbors,
    route_dev,
    wait_until,
)

logger = logging.getLogger(__name__)

SEGMENT_TOPOS = [
    "switch-star.gml",
    "switch-line.gml",
    "switch-cascade.gml",
    "switch-mixed-20.gml",
]
# a member of a segment whose port fails keeps the carrier of the others up, so they
# only notice it by missing messages: kirad probes a neighbor not heard for 30 s, and
# hears its hellos every 15 to 45 s in a quiet network
SILENT_FAILURE_TIMEOUT = 60.0
REDISCOVERY_TIMEOUT = 15.0
# a repair without carrier change: kirad hears the neighbors again with their next hello
SILENT_REPAIR_TIMEOUT = 60.0


def start(kirad: Path, topology) -> KIRATest:
    return KIRATest[str](topology, kirad_binary=kirad)


@pytest.mark.parametrize("topo", SEGMENT_TOPOS)
def test_segment_neighbors_on_their_interface(kirad_small_k, topos_dir, topo, subtests):
    """Every member lists every other member of its segments as a neighbor, on the
    interface of its port, and routes to it over that interface.
    """
    test = start(kirad_small_k, topos_dir / topo)
    assert wait_until(lambda: knows_neighbors(test), 30) is not None, {
        str(n): (neighbors(n), expected_neighbors(test, n)) for n in test.topology.nodes
    }

    for x, y, link in test.topology.links:
        paths = [
            p for p in test.topology.physical_links[x, y] if isinstance(p, SegmentPath)
        ]
        if not paths:
            continue
        nx_, ny = test.topology.nodes[x], test.topology.nodes[y]
        with subtests.test(msg="interface", x=x, y=y):
            ifname = link.id(nx_)
            table = nx_.kirad.underlay_neighbor_table(
                state="bidirectional", interface_id=ifindex(nx_, ifname)
            )
            assert table is not None
            assert ny.node_id.hex() in {n["id"] for n in table["neighbors"]}
        with subtests.test(msg="route", x=x, y=y):
            assert route_dev(nx_, ny) == link.id(nx_)
            assert nx_.ping(ny.node_id.to_node_ip(), packets=1, verbose=0)


def test_unicast_doesnt_reach_other_members(kirad_small_k, topos_dir):
    """Frames between two members of a segment don't reach a third one.

    The switch floods only multicast (kirad's discovery) and unknown unicast. A node
    that sends unicast to the broadcast address, or a switch that never learns the
    addresses, would load every member with the traffic of the others.
    """
    test = start(kirad_small_k, topos_dir / "switch-star.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    k0, k1, k2 = (test.topology.nodes[t] for t in ("k0", "k1", "k2"))
    observer = test.switch_port("k2", "s0")
    senders = {
        test.switch_port("k0", "s0").mac: k0,
        test.switch_port("k1", "s0").mac: k1,
    }
    # the switch learns the addresses with the first frames
    assert k0.ping(k1.node_id.to_node_ip(), packets=3, verbose=0)

    pinger = k0.exec(
        f"ping -i 0.05 -c 100 {k1.node_id.to_node_ip()}", logfile=subprocess.DEVNULL
    )
    frames = capture(k2, observer.node_ifname, 6.0)
    pinger.wait()

    stray = [
        f
        for f in frames
        if f.src in senders and not f.is_multicast and f.dst != observer.mac
    ]
    broadcast = [f for f in frames if f.dst == "ff:ff:ff:ff:ff:ff"]
    assert not stray, f"{len(stray)} unicast frames of k0/k1 reached k2: {stray[:3]}"
    assert not broadcast, f"{len(broadcast)} broadcast frames: {broadcast[:3]}"


def test_port_failure_is_detected_by_the_others(
    kirad_small_k, topos_dir, record_property
):
    """When the cable of one member is pulled, only it loses the carrier: the others
    have to notice the loss without it, and keep their neighborship.
    """
    test = start(kirad_small_k, topos_dir / "switch-star.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    port = test.switch_port("k0", "s0")
    k0_id = test.topology.nodes["k0"].node_id.hex()
    others = [test.topology.nodes[t] for t in ("k1", "k2", "k3")]

    port.down()
    detected = wait_until(
        lambda: all(k0_id not in neighbors(n, state=None) for n in others),
        SILENT_FAILURE_TIMEOUT,
    )
    record_property("silent_detection_s", detected)
    assert detected is not None, {str(n): neighbors(n, None) for n in others}
    for n in others:
        assert neighbors(n) == expected_neighbors(test, n), n
    k1, k2 = others[0], others[1]
    assert k1.ping(k2.node_id.to_node_ip(), packets=3, verbose=0)

    port.up()
    rediscovered = wait_until(lambda: knows_neighbors(test), REDISCOVERY_TIMEOUT)
    record_property("rediscovery_s", rediscovered)
    assert rediscovered is not None


def test_hung_port_is_detected_on_both_sides(kirad_small_k, topos_dir, record_property):
    """A hung port drops all frames but keeps the carrier, so its member has no hint
    either: it and the others have to notice the loss of each other.
    """
    test = start(kirad_small_k, topos_dir / "switch-star.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    port = test.switch_port("k0", "s0")
    k0 = test.topology.nodes["k0"]
    others = [test.topology.nodes[t] for t in ("k1", "k2", "k3")]
    other_ids = {n.node_id.hex() for n in others}

    def carrier() -> bool:
        out = k0.ip("-j", "link", "show", "dev", port.node_ifname).stdout
        return json.loads(out)[0]["operstate"] == "UP"

    port.down(silent=True)
    assert carrier()
    detected = wait_until(
        lambda: (
            all(k0.node_id.hex() not in neighbors(n, state=None) for n in others)
            and not other_ids & neighbors(k0, state=None)
        ),
        SILENT_FAILURE_TIMEOUT,
    )
    record_property("silent_detection_s", detected)
    assert detected is not None, {str(n): neighbors(n, None) for n in [k0, *others]}

    switch = test.switches["s0"]
    switch.down()
    switch.up()
    assert port.hung()
    assert wait_until(carrier, 5) is not None, "the hung port lost its carrier"

    port.up()
    rediscovered = wait_until(lambda: knows_neighbors(test), REDISCOVERY_TIMEOUT)
    record_property("rediscovery_s", rediscovered)
    assert rediscovered is not None


STALE_NEIGHBOR_ROUTE = (
    "kirad derives the forwarding entries again on contact events and when an"
    " interface goes down, not when a neighbor is lost silently: the route over the"
    " segment to the lost neighbor stays"
)


@pytest.mark.xfail(reason=STALE_NEIGHBOR_ROUTE, strict=False)
def test_lost_member_leaves_no_route(kirad_small_k, topos_dir):
    """Once the others lost a member whose cable was pulled, they don't route to it
    over the segment anymore (where it can't be reached).
    """
    test = start(kirad_small_k, topos_dir / "switch-star.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    k0 = test.topology.nodes["k0"]
    others = [test.topology.nodes[t] for t in ("k1", "k2", "k3")]
    test.switch_port("k0", "s0").down()
    assert wait_until(
        lambda: all(k0.node_id.hex() not in neighbors(n, state=None) for n in others),
        SILENT_FAILURE_TIMEOUT,
    )
    time.sleep(5)
    stale = {str(n): route_dev(n, k0) for n in others if route_dev(n, k0) is not None}
    assert not stale, f"routes to the lost k0 over the segment: {stale}"


@pytest.mark.parametrize("carrier", [True, False], ids=["power-off", "hung"])
def test_switch_failure(kirad_small_k, topos_dir, carrier, record_property):
    """A failing switch splits the members that have no other link; with power off
    they lose the carrier, a hung switch keeps it.

    In switch-line.gml, s0 connects k0, k1 and k2; k2 stays connected to k3 and k4 over
    s1. k0 and k1 lose all neighbors.
    """
    test = start(kirad_small_k, topos_dir / "switch-line.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None

    test.switches["s0"].down(carrier=carrier)
    converged = wait_until(lambda: knows_neighbors(test), SILENT_FAILURE_TIMEOUT)
    record_property("detection_s", converged)
    assert converged is not None, {
        str(n): (neighbors(n), expected_neighbors(test, n)) for n in test.topology.nodes
    }
    k2, k5 = test.topology.nodes["k2"], test.topology.nodes["k5"]
    assert k2.ping(k5.node_id.to_node_ip(), packets=3, verbose=0)

    test.switches["s0"].up()
    timeout = REDISCOVERY_TIMEOUT if carrier else SILENT_REPAIR_TIMEOUT
    rediscovered = wait_until(lambda: knows_neighbors(test), timeout)
    record_property("rediscovery_s", rediscovered)
    assert rediscovered is not None
    k0 = test.topology.nodes["k0"]
    assert wait_until(lambda: k0.ping(k5.node_id.to_node_ip(), 1, 1, 0), 30)


@pytest.mark.parametrize("hung", [False, True], ids=["pulled", "hung"])
def test_trunk_failure_splits_the_segment(
    kirad_small_k, topos_dir, hung, record_property
):
    """Pulling the cable between two switches, or a hung one, splits their segment in
    two, while every member keeps its carrier.
    """
    test = start(kirad_small_k, topos_dir / "switch-cascade.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    trunk = test.cable("s0", "s1")
    assert trunk is not None

    trunk.down(silent=hung)
    assert trunk.hung() == hung
    detected = wait_until(lambda: knows_neighbors(test), SILENT_FAILURE_TIMEOUT)
    record_property("detection_s", detected)
    assert detected is not None
    k0, k1 = test.topology.nodes["k0"], test.topology.nodes["k1"]
    assert k0.ping(k1.node_id.to_node_ip(), packets=3, verbose=0)

    trunk.up()
    rediscovered = wait_until(lambda: knows_neighbors(test), SILENT_REPAIR_TIMEOUT)
    record_property("rediscovery_s", rediscovered)
    assert rediscovered is not None
    k4 = test.topology.nodes["k4"]
    assert wait_until(lambda: k0.ping(k4.node_id.to_node_ip(), 1, 1, 0), 30)


def test_members_that_cant_hear_each_other(kirad_small_k, topos_dir, record_property):
    """Two members of a segment that can't exchange frames (both keep the carrier and
    hear the others) reach each other over a third member.
    """
    test = start(kirad_small_k, topos_dir / "switch-star.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    k0, k1 = test.topology.nodes["k0"], test.topology.nodes["k1"]

    test.topology.links["k0", "k1"].down()
    detected = wait_until(lambda: knows_neighbors(test), SILENT_FAILURE_TIMEOUT)
    record_property("detection_s", detected)
    assert detected is not None, {
        str(n): (neighbors(n), expected_neighbors(test, n)) for n in test.topology.nodes
    }
    assert wait_until(lambda: k0.ping(k1.node_id.to_node_ip(), 1, 1, 0), 30)

    test.topology.links["k0", "k1"].up()
    rediscovered = wait_until(lambda: knows_neighbors(test), SILENT_REPAIR_TIMEOUT)
    record_property("rediscovery_s", rediscovered)
    assert rediscovered is not None


def test_one_way_link_isnt_a_neighborship(kirad_small_k, topos_dir, record_property):
    """When only one member of a pair stops hearing the other (a unidirectional link
    in the segment), neither keeps the other as a bidirectional neighbor, and they
    become neighbors again once the frames pass both ways.
    """
    test = start(kirad_small_k, topos_dir / "switch-star.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    k0, k1 = test.topology.nodes["k0"], test.topology.nodes["k1"]
    link = test.topology.links["k0", "k1"]

    link.block(k0)  # k1 doesn't hear k0 anymore, k0 still hears k1
    assert link.is_down()
    detected = wait_until(lambda: knows_neighbors(test), SILENT_FAILURE_TIMEOUT)
    record_property("detection_s", detected)
    assert detected is not None, {
        str(n): (neighbors(n), expected_neighbors(test, n)) for n in (k0, k1)
    }
    assert wait_until(lambda: k0.ping(k1.node_id.to_node_ip(), 1, 1, 0), 30)

    link.unblock(k0)
    rediscovered = wait_until(lambda: knows_neighbors(test), SILENT_REPAIR_TIMEOUT)
    record_property("rediscovery_s", rediscovered)
    assert rediscovered is not None


def test_member_restarts(kirad_small_k, topos_dir):
    """A member whose kirad restarts is rediscovered by the others of its segment."""
    test = start(kirad_small_k, topos_dir / "switch-star.gml")
    assert wait_until(lambda: knows_neighbors(test), 30) is not None
    k3 = test.topology.nodes["k3"]
    k3_id = k3.node_id.hex()
    others = [test.topology.nodes[t] for t in ("k0", "k1", "k2")]

    for _ in range(3):
        assert test.stop_daemon(k3, kill=True)
        assert wait_until(
            lambda: all(k3_id not in neighbors(n, state=None) for n in others),
            SILENT_FAILURE_TIMEOUT,
        )
        assert test.start_daemon(k3)
        assert wait_until(lambda: knows_neighbors(test), REDISCOVERY_TIMEOUT)


def test_large_segment(kirad_small_k, topos_dir, conn_helpers, record_property):
    """30 nodes on one switch: all are neighbors of each other, and the multicast
    discovery of each reaches all others.
    """
    test = start(kirad_small_k, topos_dir / "switch-30.gml")
    converged = wait_until(lambda: knows_neighbors(test), 120)
    record_property("convergence_s", converged)
    assert converged is not None
    conn_helpers.retry_sweep(
        test, conn_helpers.ping_check, test_msg="ping", max_pairs=100
    )

    # the load on one member's interface in a quiet network
    k0 = test.topology.nodes["k0"]
    port = test.switch_port("k0", "s0")
    frames = capture(k0, port.node_ifname, 10.0)
    multicast = sum(f.is_multicast for f in frames)
    record_property("frames_per_s", len(frames) / 10)
    record_property("multicast_frames_per_s", multicast / 10)
    logger.info(f"k0 receives {len(frames) / 10} frames/s ({multicast / 10} multicast)")
