import networkx as nx
import pytest
from kira_emu.expected import CableConnection, SegmentConnection
from stubs import StubTest, node_config


def line_with_segment() -> StubTest:
    """k0 - k1 by a cable, k1, k2 and k3 members of a segment at s0, k3 - k4."""
    g = nx.Graph()
    g.add_nodes_from((f"k{i}", node_config(f"k{i}")) for i in range(5))
    g.add_node("s0", switch=1)
    g.add_edges_from([("k0", "k1"), ("k1", "s0"), ("k2", "s0"), ("k3", "s0")])
    g.add_edge("k3", "k4")
    return StubTest(g)


def test_links_follow_cables_and_segments():
    test = line_with_segment()
    view = test.logical

    [cable] = view.link("k0", "k1").connections
    assert isinstance(cable, CableConnection)
    [way] = view.link("k1", "k3").connections
    assert isinstance(way, SegmentConnection)
    assert view.get("k0", "k4") is None
    with pytest.raises(KeyError):
        view.link("k0", "k4")
    assert {y for y, _ in view.links_of("k1")} == {"k0", "k2", "k3"}


def test_state_is_derived_from_the_network():
    test = line_with_segment()
    view = test.logical
    assert len(set(view.component_ids().values())) == 1

    test.cable("k3", "k4").down()
    assert not view.is_up("k3", "k4")
    assert view.component_ids()["k4"] != view.component_ids()["k0"]

    test.switches["s0"].down()
    assert not view.link("k1", "k2").is_up()
    # {k0, k1}, k2, k3 and k4
    assert len(set(view.component_ids().values())) == 4  # noqa: PLR2004
    test.switches["s0"].up()
    test.cable("k3", "k4").up()
    assert len(set(view.component_ids().values())) == 1


def test_vicinity_follows_the_links_up():
    test = line_with_segment()
    view = test.logical
    # within two hops (VICINITY_RADIUS)
    assert set(view.vicinity("k0").nodes()) == {"k1", "k2", "k3"}

    view.link("k1", "k3").down()
    vicinity = view.vicinity("k0")
    assert set(vicinity.nodes()) == {"k1", "k2"}
    assert {frozenset(e) for e in vicinity.edges()} == {
        frozenset(("k0", "k1")),
        frozenset(("k1", "k2")),
    }


def test_tid_of_node_ids():
    test = line_with_segment()
    node = test.topology.nodes["k2"]
    assert test.topology.tid_of(node.node_id) == "k2"
    assert test.topology.tid_of(node.node_id.to_node_ip()) == "k2"
    assert test.topology.tid_of("k2") == "k2"
    with pytest.raises(KeyError):
        test.topology.tid_of("s0")
