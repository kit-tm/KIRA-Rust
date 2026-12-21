from types import SimpleNamespace

import networkx as nx
from kira_emu.emulation.imager import KIRAImager


def test_the_layout_is_computed_when_first_needed():
    graph = nx.path_graph(5)
    imager = KIRAImager(
        SimpleNamespace(topology=SimpleNamespace(topology=graph, physical=graph))
    )
    # the debug shell creates the imager at its start, which mustn't lay out thousands
    # of nodes
    assert imager._pos is None
    pos = imager.pos
    assert set(pos) == set(graph)
    assert imager.pos is pos
