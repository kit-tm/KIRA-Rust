import json
from types import SimpleNamespace

import networkx as nx
from kira_emu.domain.segments import split_switches
from kira_emu.emulation.link import KIRALink
from kira_emu.emulation.switch import (
    EmulatedSegment,
    KIRASwitch,
    LinkBundle,
    SegmentLink,
    SwitchPort,
    SwitchTrunk,
)


class StubNamespace:
    """Records the commands run in it; `ip link show` answers with a MAC address."""

    def __init__(self, name: str) -> None:
        self.name = name
        self.commands: list[tuple[str, ...]] = []

    def __str__(self) -> str:
        return self.name

    def ip(self, *args: str, check: bool = True) -> SimpleNamespace:
        _ = check
        self.commands.append(("ip", *args))
        return SimpleNamespace(stdout=json.dumps([{"address": f"mac-{self.name}"}]))

    def run(self, *args: str, stdin: str | None = None) -> SimpleNamespace:
        _ = stdin
        self.commands.append(args)
        return SimpleNamespace(stdout="")


class StubVeth:
    def __init__(self, x: StubNamespace, if_x: str, y: StubNamespace, if_y: str):
        self.ns_x, self.if_x, self.ns_y, self.if_y = x, if_x, y, if_y
        self.up = True

    def ends(self) -> tuple[tuple[StubNamespace, str], tuple[StubNamespace, str]]:
        return (self.ns_x, self.if_x), (self.ns_y, self.if_y)

    def set_up(self, up: bool) -> None:
        self.up = up


def segment() -> tuple[EmulatedSegment, dict[str, StubNamespace]]:
    """Members a and b at s0, c at s1, s0 and s1 joined by a trunk."""
    g = nx.Graph()
    g.add_nodes_from(["a", "b", "c"])
    g.add_nodes_from(["s0", "s1"], switch=1)
    g.add_edges_from([("a", "s0"), ("b", "s0"), ("c", "s1"), ("s0", "s1")])
    _, [seg] = split_switches(g)
    emulated = EmulatedSegment(seg)
    namespaces = {n: StubNamespace(n) for n in ("a", "b", "c", "s0", "s1")}
    for tid in seg.switches:
        emulated.switches[tid] = KIRASwitch(tid, namespaces[tid])
    for i, port in enumerate(seg.ports):
        switch = emulated.switches[port.switch]
        veth = StubVeth(namespaces[port.node], "eth", switch.ns, f"p{i}")
        switch_port = SwitchPort(port, namespaces[port.node], switch, veth)
        switch.ports[port] = switch_port
        emulated.ports[port] = switch_port
    s0, s1 = emulated.switches["s0"], emulated.switches["s1"]
    trunk = SwitchTrunk(s0, s1, StubVeth(s0.ns, "t0", s1.ns, "t0"))
    s0.trunks.append(trunk)
    s1.trunks.append(trunk)
    emulated.trunks[frozenset(("s0", "s1"))] = trunk
    return emulated, namespaces


def link_between(emulated: EmulatedSegment, x: str, y: str) -> SegmentLink:
    path = next(
        p for p in emulated.segment.paths() if {port.node for port in p.ports} == {x, y}
    )
    return SegmentLink(emulated, path)


def test_segment_link_is_down_with_its_switch_or_port() -> None:
    emulated, _ = segment()
    link = link_between(emulated, "a", "b")
    switch = emulated.switches["s0"]
    assert not link.is_down()

    switch.down()
    assert link.is_down()
    switch.up()
    assert not link.is_down()

    emulated.ports[link.path.ports[0]].down()
    assert link.is_down()


def added_elements(ns: StubNamespace) -> list[str]:
    """The elements added to the nft set of blocked frames in the switch."""
    return [c[-1] for c in ns.commands if c[:2] == ("nft", "add")]


def test_one_way_block_drops_the_frames_of_one_member_at_the_other_port() -> None:
    emulated, ns = segment()
    link = link_between(emulated, "a", "c")
    a = ns["a"]
    a_port, c_port = (
        next(p for p in emulated.ports.values() if p.node == ns[n]) for n in "ac"
    )

    link.block(a)
    assert link.blocked() == {a}
    assert link.is_down()
    assert link.hung()
    # dropped where the frames of a leave c's bridge, so only the way a -> c
    assert added_elements(ns["s1"]) == [f"{{ {c_port.bridge_ifname} . mac-a }}"]
    assert added_elements(ns["s0"]) == []
    assert a_port.is_up()

    link.unblock(a)
    assert link.blocked() == set()
    assert not link.is_down()


def test_down_blocks_both_directions_and_up_repairs_them() -> None:
    emulated, _ = segment()
    link = link_between(emulated, "a", "b")

    link.down()
    assert link.blocked() == set(link.nodes)
    link.down()  # nothing more to block
    link.up()
    assert link.blocked() == set()
    assert not link.is_down()


def test_trunk_hangs_with_the_carrier_and_keeps_it_over_a_power_cycle() -> None:
    emulated, ns = segment()
    trunk = emulated.trunks[frozenset(("s0", "s1"))]
    ac = link_between(emulated, "a", "c")

    trunk.down(silent=True)
    assert trunk.hung()
    assert trunk.veth.up
    assert ac.is_down()
    assert any(c[:3] == ("nft", "-f", "-") for c in ns["s0"].commands)

    s0 = emulated.switches["s0"]
    s0.down()
    assert not trunk.veth.up
    s0.up()
    assert trunk.veth.up, "the hung trunk lost its carrier"
    assert trunk.hung()

    trunk.up()
    assert not trunk.hung()
    assert not ac.is_down()
    assert ("nft", "delete", "chain", "netdev", "kiratest", "silent_t0") in ns[
        "s0"
    ].commands


def test_pulled_trunk_loses_the_carrier() -> None:
    emulated, _ = segment()
    trunk = emulated.trunks[frozenset(("s0", "s1"))]

    trunk.down()
    assert not trunk.veth.up
    assert not trunk.hung()
    trunk.up()
    assert trunk.veth.up


def test_bundle_is_down_once_all_its_links_are() -> None:
    first, second = (
        KIRALink("a", "b", StubVeth(StubNamespace("a"), "x", StubNamespace("b"), "y"))
        for _ in range(2)
    )
    bundle = LinkBundle([first, second])

    first.down()
    assert not bundle.is_down()
    second.down(silent=True)
    assert bundle.is_down()
    assert not bundle.hung()
    first.up()
    first.down(silent=True)
    assert bundle.hung()
