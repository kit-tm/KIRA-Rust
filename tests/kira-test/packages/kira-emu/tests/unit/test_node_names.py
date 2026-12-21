import networkx as nx
from kira_common.node_config import NodeConfig
from kira_emu.domain.node_names import config_names
from ns_emu.cluster import Cluster, assign_nodes


def test_pinned_node_by_config_name() -> None:
    graph = nx.relabel_nodes(nx.cycle_graph(4), str)
    for tid in graph:
        graph.nodes[tid]["config"] = {"name": f"k{tid}"}
    graph.nodes["3"]["config"] = NodeConfig(name="k3")
    raw = {"hosts": {"a": {"address": "192.0.2.1", "nodes": ["k2", "k3"]}}}
    assignment = assign_nodes(graph, Cluster.from_dict(raw, "a").hosts, config_names)
    assert assignment["2"] == assignment["3"] == "a"
