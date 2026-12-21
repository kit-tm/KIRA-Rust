from collections.abc import Mapping

import networkx as nx
import pytest
from ns_emu.topology import (
    Edge,
    HostKind,
    NodeKind,
    PhysicalTopology,
    Port,
    SwitchKind,
    TopologyError,
    TopologyRule,
    bridge_options,
)


def graph(
    hosts: list[str], switches: dict[str, dict], edges: list[str], multi=False
) -> nx.Graph:
    """Hosts, switches with their attributes, edges as "x-y"."""
    g = nx.MultiGraph() if multi else nx.Graph()
    g.add_nodes_from(hosts)
    for s, attributes in switches.items():
        g.add_node(s, switch=1, **attributes)
    g.add_edges_from(edge.split("-") for edge in edges)
    return g


def test_nodes_by_kind() -> None:
    t = PhysicalTopology(graph(["a", "b"], {"s0": {}}, ["a-s0", "b-s0"]))

    assert t.hosts() == ["a", "b"]
    assert t.switches() == ["s0"]
    assert t.kind("s0") == "switch"
    assert t.is_switch("s0")
    assert not t.is_switch("a")


def test_parallel_cables_have_keys() -> None:
    t = PhysicalTopology(graph(["a", "b"], {}, ["a-b", "a-b"], multi=True))
    assert list(t.edges()) == [Edge("a", "b", 0), Edge("a", "b", 1)]


def test_members_of_a_segment() -> None:
    t = PhysicalTopology(
        graph(["a", "b", "c", "d"], {"s0": {}}, ["a-s0", "b-s0", "c-s0", "c-d"])
    )
    [segment] = t.segments
    assert segment.members == ["a", "b", "c"]
    assert segment.trunks == []


def test_trunks_join_switches_to_one_segment() -> None:
    t = PhysicalTopology(
        graph(["a", "b", "c"], {"s0": {}, "s1": {}}, ["a-s0", "s0-s1", "b-s1", "c-s1"])
    )
    [segment] = t.segments

    assert segment.name == "s0"
    assert segment.switches == ["s0", "s1"]
    assert segment.trunks == [Edge("s0", "s1")]
    a, b, c = Port("a", "s0"), Port("b", "s1"), Port("c", "s1")
    assert segment.ports == [a, b, c]
    assert segment.switch_path(a, c) == ["s0", "s1"]
    assert segment.switch_path(b, c) == ["s1"]


def test_separate_segments() -> None:
    t = PhysicalTopology(
        graph(["a", "r", "b"], {"s1": {}, "s0": {}}, ["a-s0", "r-s0", "r-s1", "b-s1"])
    )
    assert [s.name for s in t.segments] == ["s0", "s1"]


def test_several_ports_in_one_segment() -> None:
    t = PhysicalTopology(
        graph(["a", "b"], {"s0": {}, "s1": {}}, ["s0-s1", "a-s0", "a-s1", "b-s1"])
    )
    [segment] = t.segments
    assert segment.ports_of("a") == [Port("a", "s0"), Port("a", "s1")]
    assert segment.members == ["a", "b"]


@pytest.mark.parametrize(
    ("hosts", "switches", "edges", "message"),
    [
        (["a"], {"s0": {"config": {}}}, ["a-s0"], "unknown attributes"),
        (["a"], {"s0": {"stp": 1}}, ["a-s0"], "unknown attributes"),
        (
            ["a"],
            {"s0": {}, "s1": {}, "s2": {}},
            ["s0-s1", "s1-s2", "s2-s0", "a-s0"],
            "loop",
        ),
        (["a", "b"], {}, ["a-a", "a-b"], "link to itself"),
    ],
)
def test_topologies_that_cant_be_emulated(
    hosts: list[str], switches: dict, edges: list[str], message: str
) -> None:
    with pytest.raises(TopologyError, match=message):
        PhysicalTopology(graph(hosts, switches, edges))


def test_parallel_trunks_are_a_loop() -> None:
    g = graph(["a"], {"s0": {}, "s1": {}}, ["s0-s1", "s0-s1", "a-s0"], multi=True)
    with pytest.raises(TopologyError, match="loop"):
        PhysicalTopology(g)


def test_new_node_kinds_need_no_change_of_the_topology() -> None:
    class RouterKind(NodeKind):
        name = "router"

        def matches(self, attributes: Mapping) -> bool:
            return bool(attributes.get("router"))

    g = graph(["a"], {"s0": {}}, ["a-s0", "r-s0"])
    g.nodes["r"]["router"] = 1
    t = PhysicalTopology(g, kinds=[RouterKind(), SwitchKind(), HostKind()])

    assert t.nodes_of_kind("router") == ["r"]
    assert t.hosts() == ["a"]


def test_new_rules_need_no_change_of_the_topology() -> None:
    class AtMostTwoHosts(TopologyRule):
        def check(self, topology: PhysicalTopology) -> None:
            if len(topology.hosts()) > 2:
                raise TopologyError("too many hosts")

    with pytest.raises(TopologyError, match="too many hosts"):
        PhysicalTopology(graph(["a", "b", "c"], {}, []), rules=[AtMostTwoHosts()])


def test_bridge_options() -> None:
    assert bridge_options({"switch": 1}) == ["stp_state", "0", "mcast_snooping", "0"]
    assert bridge_options(
        {"switch": 1, "snooping": 1, "querier": 1, "membership_interval": 2.5}
    ) == [
        "stp_state", "0", "mcast_snooping", "1",
        "mcast_querier", "1",
        "mcast_membership_interval", "250",
    ]  # fmt: skip
