import networkx as nx
from ns_emu.cluster import (
    Cluster,
    CreateVxlans,
    ForeignCable,
    ForeignCableFactory,
    VxlanCable,
    VxlanCableFactory,
)
from ns_emu.network import Network, VethCable
from ns_emu.network.builders import HostBuilder
from ns_emu.network.defaults import default_factories
from ns_emu.network.setup import BuildCables, BuildDevices, BuildSegments
from ns_emu.topology import PhysicalTopology

HOSTS = {
    "hosts": {
        "a": {"address": "192.0.2.1", "nodes": ["0", "1"]},
        "b": {"address": "192.0.2.2", "nodes": ["2"]},
        "c": {"address": "192.0.2.3", "nodes": ["3"]},
    }
}


def cluster_network(local: str) -> tuple[Cluster, Network]:
    graph = nx.relabel_nodes(nx.cycle_graph(4), str)  # 0-1-2-3-0
    cluster = Cluster.from_dict(HOSTS, local)
    cluster.assign(graph)
    network = Network(
        PhysicalTopology(graph),
        "t",
        is_local=cluster.is_local,
        builders=[HostBuilder()],
        factories=[
            *default_factories(),
            VxlanCableFactory(cluster),
            ForeignCableFactory(cluster),
        ],
        steps=[BuildDevices(), BuildSegments(), BuildCables()],
    )
    network.setup()
    return cluster, network


def test_cables_of_a_cluster():
    _, network = cluster_network("a")

    assert list(network.hosts) == ["0", "1"]
    assert isinstance(network.cable("0", "1"), VethCable)
    to_b, to_c = network.cable("1", "2"), network.cable("0", "3")
    assert isinstance(to_b, VxlanCable)
    assert isinstance(to_c, VxlanCable)
    assert (to_b.ns, to_b.remote_host) == (network.hosts["1"], "b")
    assert (to_c.ns, to_c.remote_host) == (network.hosts["0"], "c")
    foreign = network.cable("2", "3")
    assert isinstance(foreign, ForeignCable)
    assert foreign.hosts == ("b", "c")


def test_both_hosts_agree_on_the_vni():
    _, at_a = cluster_network("a")
    _, at_b = cluster_network("b")
    assert at_a.cable("1", "2").link.vni == at_b.cable("1", "2").link.vni


class RecordingCluster:
    def __init__(self) -> None:
        self.created: list[tuple[str, str]] = []

    def create_vxlan(self, link, ns) -> None:
        self.created.append((link.remote_tid, ns.id))


def test_vxlans_are_created_for_the_vxlan_cables():
    _, network = cluster_network("a")
    recorder = RecordingCluster()
    CreateVxlans(recorder).run(network)
    assert sorted(recorder.created) == [("2", "t-1"), ("3", "t-0")]
