"""Emulated topologies without network namespaces: the links and switches of a
KIRATest whose commands only get recorded.
"""

import json
from types import SimpleNamespace

import networkx as nx
from kira_common.node_config import NodeConfig
from kira_emu.domain.segments import SegmentPath
from kira_emu.domain.topology import KIRATopology
from kira_emu.emulation.link import KIRALink
from kira_emu.emulation.node import KIRANode
from kira_emu.emulation.switch import LinkBundle, SegmentLink
from kira_emu.emulation.test import KIRATest
from ns_emu.network import EmulatedSegment, Switch, SwitchPort, Trunk, VethCable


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


class StubTest:
    """The links, switches and lookups of a KIRATest, set up like it does."""

    cable = KIRATest.cable
    cables_of = KIRATest.cables_of
    blocked_links = KIRATest.blocked_links
    cluster = None

    def __init__(self, graph: nx.Graph) -> None:
        self.topology = KIRATopology(graph)
        self.namespaces: dict[str, StubNamespace] = {}
        self.switches: dict = {}
        self.segments: dict[str, EmulatedSegment] = {}
        self.cables: dict = {}
        for tid, cfg in self.topology.configs():
            self.topology.nodes[tid] = KIRANode(cfg, f"stub-{tid}")
        self._set_up_switches()
        self._set_up_links()

    def ns(self, name: str) -> StubNamespace:
        return self.namespaces.setdefault(name, StubNamespace(name))

    def _set_up_switches(self) -> None:
        for segment in self.topology.segments.values():
            emulated = EmulatedSegment(segment)
            self.segments[segment.name] = emulated
            for tid in segment.switches:
                switch = Switch(tid, self.ns(tid))
                self.switches[tid] = switch
                emulated.switches[tid] = switch
            for i, port in enumerate(segment.ports):
                switch = self.switches[port.switch]
                veth = StubVeth(
                    self.ns(port.node), f"to-{port.switch}", switch.ns, f"p{i}"
                )
                node = self.topology.nodes[port.node]
                switch_port = SwitchPort(port, node, switch, veth)
                switch_port.__dict__["mac"] = f"mac-{port.node}"
                switch.ports[port] = switch_port
                emulated.ports[port] = switch_port
                self.cables[port.node, port.switch, port.key] = switch_port
            for trunk_edge in segment.trunks:
                x, y, key = trunk_edge.x, trunk_edge.y, trunk_edge.key
                sx, sy = self.switches[x], self.switches[y]
                trunk = Trunk(sx, sy, StubVeth(sx.ns, f"t-{y}", sy.ns, f"t-{x}"))
                sx.trunks.append(trunk)
                sy.trunks.append(trunk)
                emulated.trunks[frozenset((x, y))] = trunk
                self.cables[x, y, key] = trunk

    def _set_up_links(self) -> None:
        nodes = self.topology.nodes
        for x, y, specs in self.topology.physical_links:
            links: list[KIRALink] = []
            for spec in specs:
                if isinstance(spec, SegmentPath):
                    links.append(SegmentLink(self.segments[spec.segment], spec))
                    continue
                veth = StubVeth(self.ns(x), f"to-{y}", self.ns(y), f"to-{x}")
                cable = VethCable(veth)
                self.cables[x, y, spec.key] = cable
                links.append(KIRALink(nodes[x], nodes[y], cable))
            self.topology.links[x, y] = (
                links[0] if len(links) == 1 else LinkBundle(links)
            )


def node_config(name: str) -> dict:
    return {"config": NodeConfig(name=name).asdict()}
