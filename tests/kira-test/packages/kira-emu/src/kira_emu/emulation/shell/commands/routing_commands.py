from __future__ import annotations

import argparse
import json

from kira_common.domain import PathIP
from ns_emu.shell import with_argparser

from kira_emu.emulation.shell.util import StoreKIRAIP, StoreNode
from kira_emu.node import KIRANode


class RoutingCommands:
    """Commands on what kirad reports and how the nodes forward: `routing_table`,
    `contacts`, `uln_table`, `vicinity_graph`, `next_ip`, `next_hop`, `path` and
    `traceroute`.
    """

    @property
    def _routing_table_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Dumps the routing table of a node."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        return parser

    @with_argparser("_routing_table_parser")
    def do_routing_table(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node

        res = node.kirad.routing_table()
        if res is None:
            print("ERR: kirad didn't answer")
            self._cmd_failed()
            return
        print(self.sub_nid_name(json.dumps(res, indent=2)))

    @property
    def _contacts_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Contacts and their paths of a node."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        return parser

    @with_argparser("_contacts_parser")
    def do_contacts(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node

        for path in node.reported.paths_routing_table() or []:
            contact = self.test.topology.nodes.get(path[-1]) or "???"
            path_str = self.test.topology.display_path(path)

            print(f"{contact:>3} ==> {path_str}")

    @property
    def _uln_table_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Dumps the underlay neighbor table of a node."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        return parser

    @with_argparser("_uln_table_parser")
    def do_uln_table(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node

        res = node.kirad.underlay_neighbor_table()
        if res is None:
            print("ERR: kirad didn't answer")
            self._cmd_failed()
            return
        print(self.sub_nid_name(json.dumps(res, indent=2)))

    @property
    def _vicinity_graph_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Dumps the vicinity graph of a node."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        return parser

    @with_argparser("_vicinity_graph_parser")
    def do_vicinity_graph(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node

        res = node.kirad.vicinity_graph()
        if res is None:
            print("ERR: kirad didn't answer")
            self._cmd_failed()
            return
        print(self.sub_nid_name(json.dumps(res, indent=2)))

    @property
    def _next_ip_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser()
        parser.add_argument(
            "node",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        parser.add_argument(
            "kira_ip",
            action=StoreKIRAIP,
            help="lookup address",
        )
        return parser

    @with_argparser("_next_ip_parser")
    def do_next_ip(self, args: argparse.Namespace) -> None:
        node = args.node
        kira_ip = args.kira_ip

        next_ip = node.forwarding.next_ip(kira_ip)
        print()
        print(next_ip)
        if next_ip is None:
            self._cmd_failed()

    @property
    def _next_hop_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser()
        parser.add_argument(
            "node",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        parser.add_argument(
            "kira_ip",
            action=StoreKIRAIP,
            help="lookup address",
        )
        return parser

    @with_argparser("_next_hop_parser")
    def do_next_hop(self, args: argparse.Namespace) -> None:
        node = args.node
        kira_ip = args.kira_ip

        next_hop = node.forwarding.next_hop(kira_ip)
        print()
        print(next_hop)
        if next_hop is None:
            self._cmd_failed()

    @property
    def _path_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(description="Lookup Path-ID on the node.")
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        parser.add_argument(
            "path_ip",
            nargs="?",
            type=PathIP,
            help="lookup address",
        )
        return parser

    @with_argparser("_path_parser")
    def do_path(self, args: argparse.Namespace) -> None:
        node = args.node
        ip = args.path_ip

        if ip is None:
            paths = node.reported.paths_routing_table()
            if paths is None:
                self._cmd_failed()
                return
        else:
            path = node.reported.path(ip.to_path_id())
            if path is None:
                print(f"ERR: Unknown PathIP: {ip}")
                self._cmd_failed()
                return
            paths = [path]

        for path in paths:
            path_str = self.test.topology.display_path(path)
            path_ip = path.to_path_ip()
            print(f"{path_ip} ==> {path_str}")

    @property
    def _traceroute_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Simulate traceroutes of fast-forwarding paths."
        )
        parser.add_argument(
            "source",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="source node",
        )
        parser.add_argument(
            "destination",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="destination node",
        )
        parser.add_argument(
            "-v", "--verbose", action="store_true", help="print successful traceroutes"
        )
        parser.add_argument(
            "-f", "--failed", action="store_true", help="display only failed traces"
        )

        return parser

    @with_argparser("_traceroute_parser")
    def do_traceroute(self, args: argparse.Namespace) -> None:
        src = args.source
        dst = args.destination

        specific_trace = src is not None and dst is not None
        srcs = [src] if src is not None else self.test.topology.nodes
        dsts = [dst] if dst is not None else self.test.topology.nodes
        conn = dict(self.test.logical.connected_components())

        for src in srcs:
            for dst in dsts:
                if conn[src] != conn[dst] and not specific_trace:
                    continue

                if not self.quiet and not args.verbose:
                    print(f"{src:>3} --> {dst:>3} ...", end="\r")
                success = self.test.traceroute(src, dst, verbose=args.verbose)
                if success is None:
                    # left this host, the rest of the path can't be followed
                    end = "\r" if args.failed else "\n"
                    print(f"{src:>3} --> {dst:>3} ↷ (via other host)", end=end)
                    continue
                end = "\r" if args.failed and success else "\n"
                mark = "✓   " if success else "✗   "
                print(f"{src:>3} --> {dst:>3} {mark}", end=end, flush=True)

                # only show unsuccessful traceroutes
                if not success and not args.verbose:
                    self._cmd_failed()
                    self.test.traceroute(src, dst, verbose=True)
                    print()
                    print("==============================================")
                    print()
