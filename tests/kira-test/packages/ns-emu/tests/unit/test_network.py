from collections.abc import Hashable, Mapping

import networkx as nx
import pytest
from ns_emu.netns import Namespace
from ns_emu.network import Host, Network, SwitchPort, Trunk, VethCable
from ns_emu.network.builders import HostBuilder, NodeBuilder, SwitchBuilder
from ns_emu.network.defaults import default_factories, insert_after
from ns_emu.network.factories import CableFactory
from ns_emu.network.setup import (
    BuildCables,
    BuildDevices,
    BuildSegments,
    SetupStep,
)
from ns_emu.topology import Edge, NodeKind, PhysicalTopology, SwitchKind, TopologyError
from ns_emu.topology.host_kind import HostKind

# the steps that only build objects, no namespaces
DRY = [BuildDevices(), BuildSegments(), BuildCables()]


def topology(edges: list[str], switches=(), multi=False, **kwargs) -> PhysicalTopology:
    g = nx.MultiGraph() if multi else nx.Graph()
    for s in switches:
        g.add_node(s, switch=1)
    g.add_edges_from(edge.split("-") for edge in edges)
    return PhysicalTopology(g, **kwargs)


def dry_network(t: PhysicalTopology, **kwargs) -> Network:
    network = Network(t, "t", steps=kwargs.pop("steps", DRY), **kwargs)
    network.setup()
    return network


def test_hosts_switches_and_cables():
    n = dry_network(topology(["a-s0", "b-s0", "s0-s1", "c-s1", "a-c"], ["s0", "s1"]))

    assert list(n.hosts) == ["a", "b", "c"]
    assert [ns.id for ns in n.hosts.values()] == ["t-0", "t-1", "t-2"]
    assert list(n.switches) == ["s0", "s1"]
    assert {key: type(c) for key, c in n.cables.items()} == {
        ("a", "s0", 0): SwitchPort,
        ("b", "s0", 0): SwitchPort,
        ("s0", "s1", 0): Trunk,
        ("c", "s1", 0): SwitchPort,
        ("a", "c", 0): VethCable,
    }
    [segment] = n.segments.values()
    assert set(segment.ports) == {p.port for p in n.switches["s0"].ports.values()} | {
        p.port for p in n.switches["s1"].ports.values()
    }
    assert n.cable("s0", "a") is n.cable("a", "s0")
    assert [(other, key) for other, key, _ in n.cables_of("a")] == [("s0", 0), ("c", 0)]


def test_interface_names():
    n = dry_network(topology(["a-b", "a-b", "a-s0", "b-s0"], ["s0"], multi=True))

    assert n.cable("a", "b", 0).veth.ends()[0][1] == "nanb"
    assert n.cable("a", "b", 1).veth.ends()[0][1] == "nanb_1"
    port = n.cable("a", "s0")
    assert (port.node_ifname, port.bridge_ifname) == ("nans0", "p1")
    assert n.cable("b", "s0").bridge_ifname == "p2"


def test_long_names_fall_back_to_numbers():
    long = "averylonghostname"
    n = dry_network(topology([f"{long}-b"]))
    assert n.cable(long, "b").veth.ends() == (
        (n.hosts[long], "i1"),
        (n.hosts["b"], "i0"),
    )


def test_plan_batches_the_setup():
    n = dry_network(topology(["a-s0", "s0-s1"], ["s0", "s1"]))
    s0 = n.switches["s0"].ns

    assert len(n.plan.veths) == 2
    assert n.plan.bridges[s0] == ["stp_state", "0", "mcast_snooping", "0"]
    assert n.plan.interfaces[s0] == ["br0", "p1", "t2"]
    assert n.plan.bridge_ports[s0] == ["p1", "t2"]


def test_only_local_hosts_are_emulated():
    n = dry_network(topology(["a-b", "b-c"]), is_local=lambda tid: tid != "c")
    assert list(n.hosts) == ["a", "b"]
    assert list(n.cables) == [("a", "b", 0)]


def test_new_cable_factories_need_no_change_of_the_network():
    class Tunnel(VethCable):
        pass

    class TunnelFactory(CableFactory):
        def accepts(self, network, edge):
            return network.topology.edge_attributes(edge).get("tunnel") == 1

        def create(self, network, edge):
            return Tunnel(default_factories()[0].create(network, edge).veth)

    g = nx.Graph()
    g.add_edge("a", "b", tunnel=1)
    g.add_edge("b", "c")
    n = dry_network(
        PhysicalTopology(g), factories=[TunnelFactory(), *default_factories()]
    )
    assert type(n.cable("a", "b")) is Tunnel
    assert type(n.cable("b", "c")) is VethCable


def test_new_node_kinds_need_a_builder():
    class RouterKind(NodeKind):
        name = "router"

        def matches(self, attributes: Mapping) -> bool:
            return bool(attributes.get("router"))

    class RouterBuilder(NodeBuilder):
        kind = "router"

        def build(self, network, tid: Hashable) -> None:
            network.add_host(tid, Namespace(f"{network.prefix}-r"))

    g = nx.Graph()
    g.add_node("r", router=1)
    g.add_edge("a", "r")
    t = PhysicalTopology(g, kinds=[RouterKind(), SwitchKind(), HostKind()])
    with pytest.raises(TopologyError, match="no builder"):
        dry_network(t)

    n = dry_network(t, builders=[HostBuilder(), SwitchBuilder(), RouterBuilder()])
    assert n.hosts["r"].id == "t-r"
    assert isinstance(n.cable("a", "r"), VethCable)


def test_new_steps_run_in_their_place():
    ran = []

    class Record(SetupStep):
        def run(self, network):
            ran.append(len(network.cables))

    dry_network(topology(["a-b"]), steps=insert_after(DRY, BuildDevices, Record()))
    dry_network(topology(["a-b"]), steps=insert_after(DRY, BuildCables, Record()))
    assert ran == [0, 1]


def test_namespaces_come_from_the_builders_factories():
    made = []

    def factory(tid, attributes, ns_id):
        made.append((tid, ns_id))
        return Namespace(ns_id)

    dry_network(
        topology(["a-s0"], ["s0"]),
        builders=[HostBuilder(factory), SwitchBuilder(factory)],
    )
    assert made == [("s0", "t-s0"), ("a", "t-0")]


def test_cables_of_unknown_kinds_are_rejected():
    with pytest.raises(TopologyError, match="no kind of cable"):
        dry_network(topology(["a-b"]), factories=[])


def test_edge_keys():
    n = dry_network(topology(["a-b", "a-b"], multi=True))
    assert set(n.cables) == {("a", "b", 0), ("a", "b", 1)}
    assert Edge("a", "b", 1).other("a") == "b"


def test_hosts_are_hosts_named_by_their_label():
    n = dry_network(topology(["a-s0", "b-s0"], ["s0"]))
    assert all(isinstance(host, Host) for host in n.hosts.values())
    assert [str(host) for host in n.hosts.values()] == ["a", "b"]
    assert not isinstance(n.switches["s0"].ns, Host)
