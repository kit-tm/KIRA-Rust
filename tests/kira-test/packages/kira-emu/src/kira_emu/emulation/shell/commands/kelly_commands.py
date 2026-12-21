from __future__ import annotations

import argparse

from ns_emu.shell import with_argparser

from kira_emu.emulation.kelly_gui import KellyGuiProxy, component_topology, netns_path
from kira_emu.emulation.shell.util import StoreNode
from kira_emu.node import KIRANode


class KellyCommands:
    """`kelly_gui`: the KeLLy GUI of a node."""

    @property
    def _kelly_gui_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Serve the GUI of kellyd of a node on this host (kiratest --kellyd)."
                " Again with another node switches to its kellyd."
            )
        )
        parser.add_argument(
            "node",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node (name, NodeId, topology id)",
        )
        parser.add_argument(
            "-p", "--port", type=int, default=8081, help="port on this host"
        )
        parser.add_argument(
            "-b",
            "--bind",
            default="127.0.0.1",
            help="address on this host, e.g. :: for remote browsers",
        )
        parser.add_argument("--stop", action="store_true", help="stop serving the GUI")
        return parser

    @with_argparser("_kelly_gui_parser")
    def do_kelly_gui(self, args: argparse.Namespace) -> None:
        if args.stop:
            if self.kelly_gui is not None:
                self.kelly_gui.stop()
                self.kelly_gui = None
                print("Stopped serving the KeLLy GUI")
            return
        node: KIRANode | None = args.node
        if node is None:
            print("ERR: node missing")
            self._cmd_failed()
            return
        if self.unshared:
            # the namespaces exist in a network namespace of their own, not on the host
            print("ERR: the GUI needs the network of the host: run kiratest as root")
            self._cmd_failed()
            return

        topology = self.test.topology
        node_ids = {tid: cfg.node_id.hex() for tid, cfg in topology.configs()}
        names = {node_ids[tid]: cfg.name for tid, cfg in topology.configs()}
        start = topology.tid_of(node.node_id)

        def emulated() -> dict[str, list]:
            return component_topology(self.test.logical.up_graph(), node_ids, start)

        netns = netns_path(node.id)
        if self.kelly_gui is not None and self.kelly_gui.server_address[1] == args.port:
            self.kelly_gui.retarget(netns, emulated)
        else:
            if self.kelly_gui is not None:
                self.kelly_gui.stop()
                self.kelly_gui = None
            try:
                self.kelly_gui = KellyGuiProxy(
                    (args.bind, args.port), netns, lambda: names, emulated
                )
            except OSError as e:
                print(f"ERR: serving on {args.bind} port {args.port} failed: {e}")
                self._cmd_failed()
                return
            self.kelly_gui.start()
        if not node.daemons.kellyd.pids():
            print(f"WARN: no kellyd runs on {node} (start kiratest with --kellyd)")
        print(f"KeLLy GUI of {node}: {self.kelly_gui.url}")
