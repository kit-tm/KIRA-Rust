import networkx as nx
import pytest
from kira_emu.emulation.shell.debug_shell import DebugShell
from stubs import StubTest, carrier, node_config


@pytest.fixture
def test() -> StubTest:
    """k0 and k1 with two veths; k1, k2 and k3 at s0; k3 and k4 at s1, which a trunk
    joins to s0.
    """
    g = nx.MultiGraph()
    for name in ("k0", "k1", "k2", "k3", "k4"):
        g.add_node(name, **node_config(name))
    g.add_nodes_from(["s0", "s1"], switch=1)
    g.add_edges_from([("k0", "k1"), ("k0", "k1")])
    g.add_edges_from([("k1", "s0"), ("k2", "s0"), ("k3", "s0")])
    g.add_edges_from([("k3", "s1"), ("k4", "s1"), ("s0", "s1")])
    return StubTest(g)


@pytest.fixture
def shell(test: StubTest) -> DebugShell:
    return DebugShell(test)  # pyright: ignore[reportArgumentType]


def run(shell: DebugShell, capsys: pytest.CaptureFixture[str], line: str) -> list[str]:
    shell.failure = False
    shell.onecmd(line)
    return [li.strip() for li in capsys.readouterr().out.splitlines()]


def test_links_lists_the_physical_links(shell, capsys):
    assert sorted(run(shell, capsys, "links")) == sorted(
        [
            "k0 ---  k1 #0",
            "k0 ---  k1 #1",
            "k1 ---  s0",
            "k2 ---  s0",
            "k3 ---  s0",
            "k3 ---  s1",
            "k4 ---  s1",
            "s0 ---  s1",
        ]
    )
    assert sorted(run(shell, capsys, "links s1")) == [
        "k3 ---  s1",
        "k4 ---  s1",
        "s0 ---  s1",
    ]
    assert run(shell, capsys, "edges k4") == ["k4 ---  s1"]


def test_down_pulls_the_link_between_a_node_and_a_switch(test, shell, capsys):
    port = test.cable("k3", "s1")

    assert run(shell, capsys, "down s1 k3") == ["s1 -✗-  k3"]
    assert not port.is_up()
    assert not carrier(port.veth)
    assert test.cable("k3", "s0").is_up()
    assert "k3 -✗-  s1" in run(shell, capsys, "links k3")


def test_hang_keeps_the_carrier_and_up_repairs(test, shell, capsys):
    trunk = test.cable("s0", "s1")

    assert run(shell, capsys, "hang s0 s1") == ["s0 -~-  s1"]
    assert trunk.hung()
    assert carrier(trunk.veth)
    assert run(shell, capsys, "links s0 ")[-1] == "s0 -~-  s1"
    # a hung link stays hung instead of being pulled on top
    assert run(shell, capsys, "down s0 s1") == ["s0 -~-  s1 (hung)"]

    assert run(shell, capsys, "up s0 s1") == ["s0 -✔-  s1"]
    assert trunk.is_up()


def test_key_selects_one_of_parallel_links(test, shell, capsys):
    assert run(shell, capsys, "down k0 k1 --key 1") == ["k0 -✗-  k1 #1"]
    assert test.cable("k0", "k1", 0).is_up()
    assert not test.cable("k0", "k1", 1).is_up()
    assert test.logical.link("k0", "k1").is_up()


def test_one_end_means_all_its_links(test, shell, capsys):
    assert sorted(run(shell, capsys, "down k1")) == [
        "k1 -✗-  k0 #0",
        "k1 -✗-  k0 #1",
        "k1 -✗-  s0",
    ]
    assert not any(cable.is_up() for _, _, cable in test.cables_of("k1"))
    assert test.cable("k2", "s0").is_up()


def test_link_takes_the_mode_first(test, shell, capsys):
    assert run(shell, capsys, "link hang k4 s1") == ["k4 -~-  s1"]
    assert test.cable("k4", "s1").hung()
    assert run(shell, capsys, "link up k4") == ["k4 -✔-  s1"]


def test_members_of_a_segment_have_no_link_to_pull(test, shell, capsys):
    out = run(shell, capsys, "down k2 k3")

    assert out[0] == "no link between k2 and k3"
    assert "`block`" in out[1]
    assert out[2] == "links of k2: s0"
    assert shell.failure
    assert all(cable.is_up() for cable in test.cables.values())


def test_the_other_links_of_an_end_are_named(shell, capsys):
    out = run(shell, capsys, "down k0 s0")
    assert out == ["no link between k0 and s0", "links of k0: k1 (2 links)"]


def test_block_stops_the_switches_between_two_members(test, shell, capsys):
    # k3 has a port at s0 and at s1, one segment: two ways between k2 and k3
    k2k3 = test.logical.link("k2", "k3")
    assert len(k2k3.connections) == 2

    assert run(shell, capsys, "block k2 k3") == ["k2 -✗-  k3"]
    assert all(way.blocked() == set(way.nodes) for way in k2k3.connections)
    assert not k2k3.is_up()
    assert test.logical.link("k1", "k2").is_up()
    assert run(shell, capsys, "links k2")[1:] == ["k2 -✗-  k3 (blocked in s0)"] * 2

    assert run(shell, capsys, "unblock k2 k3") == ["k2 -✔-  k3"]
    assert k2k3.is_up()
    assert run(shell, capsys, "links k2") == ["k2 ---  s0"]


def test_block_one_way_drops_only_the_frames_from_the_first(test, shell, capsys):
    link = test.logical.link("k1", "k4")
    [way] = link.segment_connections()
    k1, k4 = test.topology.nodes["k1"], test.topology.nodes["k4"]

    assert run(shell, capsys, "block --one-way k4 k1") == ["k4 -✗→  k1"]
    assert link.blocked() == {k4}
    # dropped where the frames of k4 leave s0 to k1
    s0 = test.ns("s0").commands
    ports = {way.segment.ports[p].node: way.segment.ports[p] for p in way.path.ports}
    element = f"{{ {ports[k1].bridge_ifname} . {ports[k4].mac} }}"
    assert ("nft", "add", "element", "bridge", "nsemu", "blocked", element) in s0
    assert run(shell, capsys, "links k1")[-1] == "k4 -✗→  k1 (blocked in s0)"

    run(shell, capsys, "unblock --one-way k4 k1")
    assert link.blocked() == set()
    assert k1 not in link.blocked()


def test_block_needs_a_shared_segment(shell, capsys):
    assert run(shell, capsys, "block k0 k1") == ["k0 and k1 share no segment"]
    assert shell.failure


def test_switch_powers_off_and_hangs(test, shell, capsys):
    switch = test.switches["s1"]

    assert run(shell, capsys, "switch s1 hang") == ["switch s1: hang"]
    assert not switch.is_up()
    assert switch.powered()
    assert not test.logical.link("k3", "k4").is_up()
    run(shell, capsys, "switch s1 up")
    assert switch.is_up()
