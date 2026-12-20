"""kirad behind a switch with MLD snooping.

A snooping switch forwards multicast only to the ports that joined the group (by MLD
reports), once a querier exists. kirad discovers its neighbors by multicast to its own
group `ALL_KIRA_NODES` (`ff12::6b69:7261`), so these tests check that the members join
it, keep the membership while queries come, and recover when it is lost.

`tests/topos/switch-star-snoop.gml`: four nodes at s0 with snooping, the bridge as
querier, and short timers (query every 2 s, membership 6 s, other querier 5 s).

With these timers, the memberships of the first (unsolicited) reports time out once
after the start, before the bridge (waiting for its IPv6 address) sends its first
queries: `settled` waits for that.
"""

import logging
import time

import pytest
from kira_emu.emulation.test import KIRATest
from segment_checks import knows_neighbors, neighbors, wait_until

logger = logging.getLogger(__name__)

ALL_KIRA_NODES = "ff12::6b69:7261"
TOPO = "switch-star-snoop.gml"
MEMBERSHIP_INTERVAL = 6.0
QUERIER_INTERVAL = 5.0
REDISCOVERY_TIMEOUT = 15.0
# until the bridge queries and all members answered
SETTLE_TIME = 10.0
MEMBERS = ("k0", "k1", "k2", "k3")
# queries rare and memberships long, so a test sees what happens without a query
SLOW_QUERIES = ("mcast_query_interval", "6000", "mcast_membership_interval", "26000")

_DROP_MLD_REPORTS = """
table ip6 kiratest_mld {
    chain output {
        type filter hook output priority 0; policy accept;
        icmpv6 type { mld-listener-report, mld2-listener-report } drop
    }
}
"""


@pytest.fixture
def snooping(kirad_small_k, topos_dir) -> KIRATest:
    test = KIRATest[str](topos_dir / TOPO, kirad_binary=kirad_small_k)
    assert wait_until(lambda: knows_neighbors(test), 30) is not None, {
        str(n): neighbors(n) for n in test.topology.nodes
    }
    return test


def joined_ports(test: KIRATest) -> set[str]:
    """The members whose port joined kirad's group, by the bridge's snooping."""
    switch = test.switches["s0"]
    by_port = {p.bridge_ifname: p.port.node for p in switch.ports.values()}
    return {
        by_port[entry["port"]]
        for entry in switch.mdb()
        if entry.get("grp") == ALL_KIRA_NODES and entry.get("port") in by_port
    }


def test_members_join_kirads_group(snooping: KIRATest):
    assert wait_until(lambda: joined_ports(snooping) == set(MEMBERS), 10), (
        snooping.switches["s0"].mdb()
    )


def settled(test: KIRATest) -> None:
    """Waits until the bridge queries and all members are in kirad's group."""
    time.sleep(SETTLE_TIME)
    assert wait_until(lambda: joined_ports(test) == set(MEMBERS), 10), test.switches[
        "s0"
    ].mdb()


def test_membership_is_refreshed_by_queries(snooping: KIRATest):
    """Over several membership intervals the members answer the queries, so the
    switch keeps forwarding the discovery and no neighbor is lost.
    """
    settled(snooping)
    deadline = time.monotonic() + 4 * MEMBERSHIP_INTERVAL
    while time.monotonic() < deadline:
        assert joined_ports(snooping) == set(MEMBERS), snooping.switches["s0"].mdb()
        assert knows_neighbors(snooping)
        time.sleep(1)


def test_querier_vanishes(snooping: KIRATest):
    """Without a querier the memberships time out. The switch then floods multicast
    (no querier, no snooping), so the neighbors stay and a member restarting is
    found again.
    """
    settled(snooping)
    snooping.switches["s0"].set_options("mcast_querier", "0")
    time.sleep(QUERIER_INTERVAL + MEMBERSHIP_INTERVAL + 2)
    assert knows_neighbors(snooping)

    k3 = snooping.topology.nodes["k3"]
    assert snooping.stop_daemon(k3, kill=True)
    assert snooping.start_daemon(k3)
    assert wait_until(lambda: knows_neighbors(snooping), REDISCOVERY_TIMEOUT)


def test_lost_reports(snooping: KIRATest, record_property):
    """A member whose MLD reports are lost drops out of the group when its membership
    times out: it doesn't get the multicast of the others anymore. kirad has to cope
    with that (neighbors may become unidirectional) and recover once the reports
    pass again.
    """
    settled(snooping)
    k3 = snooping.topology.nodes["k3"]
    k3.run("nft", "-f", "-", stdin=_DROP_MLD_REPORTS)
    assert wait_until(
        lambda: "k3" not in joined_ports(snooping), 3 * MEMBERSHIP_INTERVAL
    )

    # a member restarting in the meantime has to be found by k3 as well
    k0 = snooping.topology.nodes["k0"]
    assert snooping.stop_daemon(k0, kill=True)
    assert snooping.start_daemon(k0)
    discovered = wait_until(lambda: knows_neighbors(snooping), REDISCOVERY_TIMEOUT)
    record_property("restart_discovered_without_membership_s", discovered)
    logger.info(f"k0 restarted while k3 isn't a member: converged after {discovered}")

    k3.run("nft", "delete", "table", "ip6", "kiratest_mld")
    assert wait_until(lambda: "k3" in joined_ports(snooping), 3 * MEMBERSHIP_INTERVAL)
    assert wait_until(lambda: knows_neighbors(snooping), REDISCOVERY_TIMEOUT), {
        str(n): neighbors(n, state=None) for n in snooping.topology.nodes
    }


def test_port_flap_rejoins_without_query(snooping: KIRATest):
    """After its port flaps, a member joins the group again on its own (unsolicited
    report), without waiting for the next query.
    """
    settled(snooping)
    switch = snooping.switches["s0"]
    switch.set_options(*SLOW_QUERIES)
    # the querier sends with the new interval after its next query
    time.sleep(3)
    port = snooping.switch_port("k3", "s0")

    port.down()
    assert wait_until(lambda: "k3" not in joined_ports(snooping), 5)
    port.up()
    assert wait_until(lambda: "k3" in joined_ports(snooping), 10), switch.mdb()
    assert wait_until(lambda: knows_neighbors(snooping), REDISCOVERY_TIMEOUT)


def test_late_join_without_query(snooping: KIRATest):
    """A member whose kirad starts later joins the group when it starts (unsolicited
    report), and is found without waiting for the next query.
    """
    settled(snooping)
    switch = snooping.switches["s0"]
    switch.set_options(*SLOW_QUERIES)
    time.sleep(3)
    k3 = snooping.topology.nodes["k3"]

    assert snooping.stop_daemon(k3)
    # an MLDv1 host that wasn't the last to report doesn't send Done when it leaves,
    # so the membership would stay until it times out
    switch.forget(snooping.switch_port("k3", "s0").bridge_ifname, ALL_KIRA_NODES)
    assert "k3" not in joined_ports(snooping)
    assert snooping.start_daemon(k3)
    assert wait_until(lambda: "k3" in joined_ports(snooping), 10), switch.mdb()
    assert wait_until(lambda: knows_neighbors(snooping), REDISCOVERY_TIMEOUT)
