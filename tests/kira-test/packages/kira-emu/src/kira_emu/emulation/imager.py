import io
from dataclasses import dataclass, field
from typing import Any

import matplotlib.pyplot as plt
import networkx as nx

from kira_emu.emulation.node import KIRANode
from kira_emu.emulation.test import KIRATest

COLOR_VICINITY_NODE = "#8CB63C"  # kit-maygreen
COLOR_CONTACT_NODE = "#4664AA"  # kit-blue
COLOR_ROOT_NODE = "#009682"  # kit-green
COLOR_VICINITY_EDGE = "#8CB63C"  # kit-maygreen

COLOR_MISSING_VICINITY_NODE = "#A22223"  # kit-red
COLOR_MISSING_VICINITY_EDGE = "#A22223"  # kit-red

COLOR_MISSING_VICINITY_PATH = "#DF9B1B"  # kit-orange
COLOR_MISSING_CONTACT_PATH = "#A3107C"  # kit-purple

COLOR_SWITCH = "tab:gray"
COLOR_FAILED_LINK = "#A22223"  # kit-red
# bend of the kth of parallel links, so they don't cover each other
PARALLEL_BEND = 0.25


@dataclass
class KIRAImager[T]:
    test: KIRATest[T]
    _pos: Any = field(
        init=False,
        compare=False,
        default=None,
    )

    @property
    def pos(self) -> Any:
        """The positions of the nodes, laid out when the first image is drawn.

        Not at construction: the layout takes minutes for thousands of nodes, and the
        debug shell, which creates the imager at its start, needs no image at all.
        """
        if self._pos is None:
            self.update_pos()
        return self._pos

    def update_pos(self) -> None:
        # keep pos of existing nodes but calculate new positions for new nodes; laid
        # out with the switches, so the images of the topology kirad sees (without
        # them) share the positions
        physical = nx.Graph(self.test.topology.physical)
        self._pos = nx.kamada_kawai_layout(physical, pos=self._pos)

    def image_topology(self, dpi: int = 200) -> io.BytesIO:
        """The physical topology: the nodes, the switches (squares) and the links
        between them, pulled ones red, hung ones red and dashed, and the pairs of
        segment members the switches don't forward between red and dotted (an arrow
        if only in one direction).
        """
        physical = self.test.topology.physical
        switches = set(self.test.switches)
        nodes = [n for n in physical if n not in switches]
        # a plain directed graph to draw on: parallel and one-way links are drawn
        # one by one
        canvas = nx.DiGraph()
        canvas.add_nodes_from(physical)

        styles: dict[tuple[str, str, int], list[tuple]] = {}
        for (x, y, key), cable in self.test.cables.items():
            if cable.is_up():
                style = ("black", "solid")
            elif cable.hung():
                style = (COLOR_FAILED_LINK, "dashed")
            else:
                style = (COLOR_FAILED_LINK, "solid")
            styles.setdefault((*style, key), []).append((x, y))
        for (color, line, key), edges in styles.items():
            nx.draw_networkx_edges(
                canvas,
                pos=self.pos,
                edgelist=edges,
                edge_color=color,
                style=line,
                arrows=True,
                arrowstyle="-",
                connectionstyle=f"arc3,rad={PARALLEL_BEND * key}",
            )
        both, one_way = self._blocked_pairs()
        for edges, arrow in ((both, "-"), (one_way, "-|>")):
            if edges:
                nx.draw_networkx_edges(
                    canvas,
                    pos=self.pos,
                    edgelist=edges,
                    edge_color=COLOR_FAILED_LINK,
                    style="dotted",
                    arrows=True,
                    arrowstyle=arrow,
                    arrowsize=15,
                )

        nx.draw_networkx_nodes(canvas, pos=self.pos, nodelist=nodes)
        nx.draw_networkx_nodes(
            canvas,
            pos=self.pos,
            nodelist=list(switches),
            node_shape="s",
            node_color=COLOR_SWITCH,
        )
        nx.draw_networkx_labels(canvas, pos=self.pos, font_color="w")

        buffer = io.BytesIO()
        plt.savefig(buffer, format="png", transparent=True, dpi=dpi)
        plt.clf()
        return buffer

    def _blocked_pairs(self) -> tuple[list[tuple[T, T]], list[tuple[T, T]]]:
        """The pairs of segment members the switches don't forward between, in both
        directions, and (source, receiver) of those blocked in one direction only.
        """
        topology = self.test.topology
        both, one_way = [], []
        for link in self.test.blocked_links():
            a, b = link.nodes
            if link.blocked() == {a, b}:
                both.append((topology.tid(a), topology.tid(b)))
            else:
                [source] = link.blocked()
                receiver = b if source == a else a
                one_way.append((topology.tid(source), topology.tid(receiver)))
        return both, one_way

    def image_vicinity(self, of: T, dpi: int = 200) -> io.BytesIO:
        topology = self.test.topology.topology
        node = self.test.topology.topology_nodes[of]
        vicinity = list(node.vicinity())
        vicinity_edges = list(node.vicinity_edges())
        root = of
        assert root == node.tid

        # draw other parts with their defaults first
        nx.draw_networkx(self.test.topology.topology, pos=self.pos, font_color="w")

        # draw the vicinity
        nx.draw_networkx_nodes(
            topology,
            pos=self.pos,
            nodelist=vicinity,
            node_color=COLOR_VICINITY_NODE,
        )
        nx.draw_networkx_nodes(
            topology, pos=self.pos, nodelist=[root], node_color=COLOR_ROOT_NODE
        )
        nx.draw_networkx_edges(
            topology,
            pos=self.pos,
            edgelist=vicinity_edges,
            edge_color=COLOR_VICINITY_EDGE,
            width=2,
        )

        buffer = io.BytesIO()
        plt.savefig(buffer, format="png", transparent=True, dpi=dpi)
        plt.clf()
        return buffer

    def image_node(self, node: KIRANode, dpi: int = 200) -> io.BytesIO:
        root = self.test.topology.tid(node)
        tnode = self.test.topology.topology_nodes[root]

        known_vicinity = tnode.known_vicinity(node)
        unknown_vicinity = tnode.unknown_vicinity(node)
        known_edges = tnode.known_vicinity_edges(node)
        unknown_edges = tnode.unknown_vicinity_edges(node)

        # draw other parts with their defaults first
        nx.draw_networkx(self.test.topology.topology, pos=self.pos, font_color="w")

        # draw the vicinity
        nx.draw_networkx_nodes(
            self.test.topology.topology,
            pos=self.pos,
            nodelist=list(known_vicinity),
            node_color=COLOR_VICINITY_NODE,
        )
        nx.draw_networkx_nodes(
            self.test.topology.topology,
            pos=self.pos,
            nodelist=list(unknown_vicinity),
            node_color=COLOR_MISSING_VICINITY_NODE,
        )
        nx.draw_networkx_nodes(
            self.test.topology.topology,
            pos=self.pos,
            nodelist=[root],
            node_color=COLOR_ROOT_NODE,
        )
        nx.draw_networkx_edges(
            self.test.topology.topology,
            pos=self.pos,
            edgelist=list(known_edges),
            edge_color=COLOR_VICINITY_EDGE,
            width=2,
        )
        nx.draw_networkx_edges(
            self.test.topology.topology,
            pos=self.pos,
            edgelist=list(unknown_edges),
            edge_color=COLOR_MISSING_VICINITY_EDGE,
            width=2,
        )

        buffer = io.BytesIO()
        plt.savefig(buffer, format="png", transparent=True, dpi=dpi)
        plt.clf()
        return buffer
