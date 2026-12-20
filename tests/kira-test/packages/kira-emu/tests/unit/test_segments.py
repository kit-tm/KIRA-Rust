import networkx as nx
import pytest
from kira_emu.domain.segments import (
    LINKS_KEY,
    PointToPoint,
    Port,
    SegmentPath,
    TopologyError,
    bridge_options,
    split_switches,
)
from kira_emu.domain.topology import KIRATopology


def graph(
    nodes: list[str], switches: dict[str, dict], edges: list[str], multi=False
) -> nx.Graph:
    """Nodes with a config, switches with their attributes, edges as "x-y"."""
    g = nx.MultiGraph() if multi else nx.Graph()
    for n in nodes:
        g.add_node(n, config={"name": n})
    for s, attributes in switches.items():
        g.add_node(s, switch=1, **attributes)
    g.add_edges_from(edge.split("-") for edge in edges)
    return g


def test_without_switches_the_graph_is_kept() -> None:
    g = graph(["a", "b"], {}, ["a-b"])
    logical, segments = split_switches(g)
    assert logical is g
    assert segments == []


def test_members_of_a_segment_form_a_clique() -> None:
    g = graph(["a", "b", "c", "d"], {"s0": {}}, ["a-s0", "b-s0", "c-s0", "c-d"])
    logical, [segment] = split_switches(g)

    assert set(logical) == {"a", "b", "c", "d"}
    assert {frozenset(e) for e in logical.edges} == {
        frozenset(e) for e in [("a", "b"), ("a", "c"), ("b", "c"), ("c", "d")]
    }
    assert logical.edges["a", "b"][LINKS_KEY] == [
        SegmentPath("s0", (Port("a", "s0"), Port("b", "s0")))
    ]
    assert logical.edges["c", "d"][LINKS_KEY] == [PointToPoint()]
    assert logical.nodes["a"]["config"] == {"name": "a"}
    assert segment.members == ["a", "b", "c"]


def test_trunks_join_switches_to_one_segment() -> None:
    g = graph(["a", "b", "c"], {"s0": {}, "s1": {}}, ["a-s0", "s0-s1", "b-s1", "c-s1"])
    logical, [segment] = split_switches(g)

    assert segment.name == "s0"
    assert segment.switches == ["s0", "s1"]
    a, b, c = Port("a", "s0"), Port("b", "s1"), Port("c", "s1")
    assert segment.ports == [a, b, c]
    assert segment.switch_path(a, c) == ["s0", "s1"]
    assert segment.switch_path(b, c) == ["s1"]
    assert logical.number_of_edges() == 3


def test_two_segments_bridged_by_a_node() -> None:
    g = graph(["a", "r", "b"], {"s0": {}, "s1": {}}, ["a-s0", "r-s0", "r-s1", "b-s1"])
    logical, segments = split_switches(g)

    assert [s.name for s in segments] == ["s0", "s1"]
    assert nx.shortest_path_length(logical, "a", "b") == 2


@pytest.mark.parametrize(
    ("switches", "edges", "message"),
    [
        ({"s0": {"config": {}}}, ["a-s0"], "has a config"),
        ({"s0": {"stp": 1}}, ["a-s0"], "unknown attributes"),
        (
            {"s0": {}, "s1": {}, "s2": {}},
            ["s0-s1", "s1-s2", "s2-s0", "a-s0"],
            "loop",
        ),
    ],
)
def test_topologies_that_cant_be_emulated(
    switches: dict, edges: list[str], message: str
) -> None:
    g = graph(["a", "b"], switches, edges)
    with pytest.raises(TopologyError, match=message):
        split_switches(g)


def test_parallel_trunks_are_a_loop() -> None:
    g = graph(["a"], {"s0": {}, "s1": {}}, ["s0-s1", "s0-s1", "a-s0"], multi=True)
    with pytest.raises(TopologyError, match="loop"):
        split_switches(g)


def test_parallel_point_to_point_links() -> None:
    g = graph(["a", "b"], {}, ["a-b", "a-b"], multi=True)
    logical, segments = split_switches(g)

    assert not logical.is_multigraph()
    assert logical.edges["a", "b"][LINKS_KEY] == [PointToPoint(0), PointToPoint(1)]
    assert segments == []


def test_link_and_segment_in_parallel() -> None:
    g = graph(["a", "b", "c"], {"s0": {}}, ["a-b", "a-s0", "b-s0", "c-s0"])
    logical, _ = split_switches(g)

    assert logical.edges["a", "b"][LINKS_KEY] == [
        PointToPoint(),
        SegmentPath("s0", (Port("a", "s0"), Port("b", "s0"))),
    ]


def test_two_segments_in_parallel() -> None:
    g = graph(["a", "b"], {"s0": {}, "s1": {}}, ["a-s0", "b-s0", "a-s1", "b-s1"])
    logical, segments = split_switches(g)

    assert [s.name for s in segments] == ["s0", "s1"]
    assert [p.segment for p in logical.edges["a", "b"][LINKS_KEY]] == ["s0", "s1"]


def test_several_ports_in_one_segment() -> None:
    g = graph(["a", "b"], {"s0": {}, "s1": {}}, ["s0-s1", "a-s0", "a-s1", "b-s1"])
    logical, [segment] = split_switches(g)

    assert segment.ports_of("a") == [Port("a", "s0"), Port("a", "s1")]
    paths = logical.edges["a", "b"][LINKS_KEY]
    assert {p.port("a") for p in paths} == {Port("a", "s0"), Port("a", "s1")}
    assert {p.port("b") for p in paths} == {Port("b", "s1")}
    assert not logical.has_edge("a", "a")


def test_bridge_options() -> None:
    assert bridge_options({"switch": 1}) == [
        "stp_state", "0", "mcast_snooping", "0"
    ]  # fmt: skip
    assert bridge_options(
        {"switch": 1, "snooping": 1, "querier": 1, "membership_interval": 2.5}
    ) == [
        "stp_state", "0", "mcast_snooping", "1",
        "mcast_querier", "1",
        "mcast_membership_interval", "250",
    ]  # fmt: skip


def test_topology_has_configs_only_of_kirad_nodes() -> None:
    g = graph(["a", "b", "c"], {"s0": {}}, ["a-s0", "b-s0", "b-c"])
    topology = KIRATopology(g)

    assert [tid for tid, _ in topology.configs()] == ["a", "b", "c"]
    assert topology.physical is g
    [path] = topology.physical_links["a", "b"]
    assert isinstance(path, SegmentPath)
    assert path.segment == "s0"
    assert topology.physical_links["b", "c"] == [PointToPoint()]


def test_every_link_of_a_topology_without_switches_is_point_to_point() -> None:
    topology = KIRATopology(graph(["a", "b", "c"], {}, ["a-b", "b-c"]))

    assert list(topology.physical_links) == [
        ("a", "b", [PointToPoint()]),
        ("b", "c", [PointToPoint()]),
    ]
    assert topology.physical_links["a", "b"] == [PointToPoint()]
    assert list(topology.physical_links["b", ...]) == [
        ("a", [PointToPoint()]),
        ("c", [PointToPoint()]),
    ]


def test_gml_round_trip(tmp_path) -> None:
    path = tmp_path / "topo.gml"
    path.write_text(
        "graph [\n"
        '  node [ id 0 label "a" config [ name "a" ] ]\n'
        '  node [ id 1 label "b" config [ name "b" ] ]\n'
        '  node [ id 2 label "s0" switch 1 snooping 1 ]\n'
        "  edge [ source 0 target 2 ]\n"
        "  edge [ source 1 target 2 ]\n"
        "]\n"
    )
    topology = KIRATopology(nx.read_gml(path))
    assert topology.segments["s0"].members == ["a", "b"]
    assert bridge_options(topology.physical.nodes["s0"])[3] == "1"
