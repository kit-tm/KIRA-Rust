"""Emulated topologies without network namespaces: the network and links of a
KIRATest whose commands only get recorded.
"""

import json
from types import SimpleNamespace

import networkx as nx
from kira_common.node_config import NodeConfig
from kira_emu.domain.topology import KIRATopology
from kira_emu.emulation.node import KIRANode
from kira_emu.emulation.test import KIRATest
from kira_emu.expected import LogicalView
from ns_emu.netns import Veth
from ns_emu.network import Network
from ns_emu.network.builders import HostBuilder, SwitchBuilder
from ns_emu.network.setup import BuildCables, BuildDevices, BuildSegments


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


class StubNode(KIRANode):
    """A node whose commands only get recorded, like those of a StubNamespace."""

    def __init__(self, cfg: NodeConfig, name: str) -> None:
        super().__init__(cfg, name)
        self.commands: list[tuple[str, ...]] = []

    ip = StubNamespace.ip
    run = StubNamespace.run


def carrier(veth: Veth) -> bool:
    """Whether the last `ip link set` of the veth's ends set them up."""
    states = [
        command[-1]
        for ns, ifname in veth.ends()
        for command in ns.commands
        if command[:5] == ("ip", "link", "set", "dev", ifname)
    ]
    return not states or states[-1] == "up"


class StubTest:
    """The network, links and lookups of a KIRATest, set up by the same parts without
    the steps that need namespaces.
    """

    cable = KIRATest.cable
    cables_of = KIRATest.cables_of
    blocked_links = KIRATest.blocked_links
    cables = KIRATest.cables
    switches = KIRATest.switches
    segments = KIRATest.segments
    cluster = None

    def __init__(self, graph: nx.Graph) -> None:
        self.topology = KIRATopology(graph)
        self.namespaces: dict[str, StubNamespace | StubNode] = {}
        configs = dict(self.topology.configs())

        def host(tid: str, _attributes: object, _ns_id: str) -> StubNode:
            node = StubNode(configs[tid], f"stub-{tid}")
            self.topology.nodes[tid] = node
            self.namespaces[tid] = node
            return node

        def switch(tid: str, _attributes: object, _ns_id: str) -> StubNamespace:
            return self.ns(tid)

        self.network = Network(
            self.topology.physical_topology,
            "stub",
            builders=[HostBuilder(host), SwitchBuilder(switch)],
            steps=[BuildDevices(), BuildSegments(), BuildCables()],
        )
        self.network.setup()
        self.logical = LogicalView(
            self.topology.topology,
            self.network,
            self.topology.nodes.get,
            self.topology.tid_of,
        )

    def ns(self, name: str) -> StubNamespace | StubNode:
        return self.namespaces.setdefault(name, StubNamespace(name))


def node_config(name: str) -> dict:
    return {"config": NodeConfig(name=name).asdict()}
