from __future__ import annotations

import argparse
import sys
from pathlib import Path

from ns_emu.shell import with_argparser
from PIL import Image
from term_image.image import AutoImage

from kira_emu.emulation.shell.util import StoreNode
from kira_emu.node import KIRANode


class NodeCommands:
    """Commands on the nodes and their namespaces: `nodes`, `hosts`, `node_id`,
    `exec`, `netns`, `pcap` and `show_graph`.
    """

    @property
    def _exec_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Execute arbitrary command in the network namespace of a node."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node (name, NodeId, topology id)",
        )
        parser.add_argument(
            "cmd",
            help="command that is executed in the namespace of the node",
        )
        return parser

    @with_argparser("_exec_parser")
    def do_exec(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node
        cmd = args.cmd
        print(cmd)

        p = node.exec(cmd, logfile=sys.stdout)
        exit_code = p.wait()
        if exit_code != 0:
            self._cmd_failed()
        print()

    @property
    def _node_id_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(description="Get the Node-ID of a node.")
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node (name, NodeId, topology id)",
        )
        return parser

    @with_argparser("_node_id_parser")
    def do_node_id(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node

        node_id = node.kirad.node_id()
        if node_id is None:
            print("ERR: Unable to reach kirad of the node.")
        else:
            print(node_id)

    _nodes_parser = argparse.ArgumentParser(
        description="List all nodes present in the topology."
    )

    @property
    def _pcap_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            formatter_class=argparse.RawDescriptionHelpFormatter,
            description="""\
            Capture packets sent over links of the topology.

            The packets are always captured in the network-namespace of `node_x`.
            If you omit `node_y` all links of `node_x` will be captured.

            Abort packet capture using `pkill -SIGHUP tcpdump`.

            You should use a named pipe for package capture if you want to
            watch the packets captured in real-time.
            You can create a named pipe using `mkfifo` and later watch the
            captured packets live using `wireshark -k -i <FIFO>`.
            The capture is aborted as soon as you stop the package capture in
            Wireshark.
        """,
        )
        parser.add_argument(
            "node_x",
            action=StoreNode,
            node_view=self.test.topology.nodes,
        )
        parser.add_argument(
            "node_y",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
        )
        parser.add_argument(
            "pcap",
            type=Path,
        )
        return parser

    @with_argparser("_pcap_parser")
    def do_pcap(self, args: argparse.Namespace) -> None:
        node_x: KIRANode = args.node_x
        node_y = args.node_y
        output_file = args.pcap

        x_tid = self.test.topology.tid(node_x)
        if node_y is not None:
            y_tid = self.test.topology.tid(node_y)
            assert y_tid is not None
            ys_tid = [y_tid]
        else:
            # capture all links of x
            ys_tid = [y_tid for y_tid, _ in self.test.logical.links_of(x_tid)]

        interfaces_str = ""
        for y_tid in ys_tid:
            node_y = self.test.topology.name(y_tid)
            link = self.test.logical.link(x_tid, y_tid)
            interface = link.id(node_x)
            if interface is None:
                print(f"Can't determine interface of {node_x} to {node_y}")
            else:
                interfaces_str += f"-i {interface} "
        node_x.exec(f"tcpdump {interfaces_str} -w {output_file}")

    @with_argparser(_nodes_parser)
    def do_nodes(self, args: argparse.Namespace) -> None:
        _ = args

        for n in self.test.topology.nodes:
            nid = n.node_id
            print(f"{n:>3} {nid}")

    def do_hosts(self, arg: str) -> None:
        "List the hosts of the cluster and the nodes each one emulates."
        _ = arg
        cluster = self.test.cluster
        if cluster is None:
            print("Not running in a cluster (see kiratest --cluster).")
            return
        print(cluster.describe())
        for host in cluster.hosts.values():
            names = sorted(
                (
                    self.test.topology.name(tid)
                    for tid, h in cluster.assignment.items()
                    if h == host.name
                ),
                key=lambda n: (n.rstrip("0123456789"), len(n), n),
            )
            print(f"{host.name}: {' '.join(names)}")

    def do_show_graph(self, arg: str) -> None:
        "Show the current graph of the topology."
        _ = arg

        buffer = self.imager.image_topology(dpi=400)
        img = Image.open(buffer)
        self.current_image = AutoImage(img)
        self.current_image.draw()

    @property
    def _netns_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=("Get the network namespace name of a node.")
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
        )
        return parser

    @with_argparser("_netns_parser")
    def do_netns(self, args: argparse.Namespace) -> None:
        node = args.node
        netns_name = node.id
        print(f"netnsname: {netns_name}")
