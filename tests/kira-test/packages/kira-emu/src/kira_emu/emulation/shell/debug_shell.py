from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import re
import signal
import socket
import sys
import time
import traceback
from cmd import Cmd
from collections import Counter
from collections.abc import Iterable
from functools import cached_property
from pathlib import Path
from typing import Any

import networkx as nx
from kira_common.domain import NodeID, NodeIP, PathIP
from kira_common.domain.forwarding import (
    FwdEntry,
    NodeIDEncapEntry,
    NodeIDFwdEntry,
    PathIDFwdEntry,
    PathIDSwapEntry,
)
from PIL import Image
from term_image.image import AutoImage

from kira_emu import netns
from kira_emu.emulation.imager import KIRAImager
from kira_emu.emulation.kelly_gui import KellyGuiProxy, component_topology, netns_path
from kira_emu.emulation.link import Cable, ForeignLink, KIRALink, VxlanLink
from kira_emu.emulation.node import (
    DhtError,
    EntryType,
    KIRANode,
    KIRANodeDht,
    Selector,
)
from kira_emu.emulation.shell.util import (
    StoreEndpoint,
    StoreKIRAIP,
    StoreNode,
    init_argparser,
    with_argparser,
)
from kira_emu.emulation.switch import LinkBundle, SegmentLink
from kira_emu.emulation.test import KIRATest

RED = "\x01\033[91m\x02"
GREEN = "\x01\033[92m\x02"
YELLOW = "\x01\033[93m\x02"
BLUE = "\x01\033[94m\x02"

BOLD = "\x01\033[1m\x02"
RESET = "\x01\033[0m\x02"


def _type_name(entry_type: EntryType) -> str:
    """The name of the entry type in the shell."""
    return {"single": "single entry", "array": "list", "dictionary": "dict"}[entry_type]


def _element_name(key: str, selector: Selector) -> str:
    """The key of the entry, followed by the selector of an element."""
    return key if selector is None else f"{key}[{selector}]"


@init_argparser
class DebugShell[T](Cmd):
    intro = (
        "Welcome to the debug shell of NeST-Test. "
        "Type help or ? to list commands, exit to quit.\n"
    )
    file = None
    failure = False  # a command failed
    exit_on_failure = False  # set -e
    print_cmd = False  # set -x
    quiet = False

    def __init__(
        self,
        test: KIRATest[T],
        unshared: bool = False,
        post_process_log_files: bool = False,
    ) -> None:
        super().__init__()
        self.test = test
        self.unshared = unshared
        self.kelly_gui: KellyGuiProxy | None = None
        self.imager = KIRAImager(test)
        self.post_process_log_files = post_process_log_files

        base = f"{YELLOW}kiratest{RESET}"
        if unshared:
            prefix = f"{GREEN}unshared{RESET}"
        elif test.cluster is not None:
            prefix = f"{RED}{test.cluster.local}{RESET}"
        else:
            prefix = f"{RED}{socket.gethostname()}{RESET}"
        self.prompt = f"{base}{BLUE}@{RESET}{prefix} {BOLD}${RESET} "

    @cached_property
    def _replacement_map(self) -> dict[str, str]:
        replacement_map = {}
        for _, node_cfg in self.test.topology.configs():
            nid = node_cfg.node_id.hex()
            ipv6 = node_cfg.ipv6.compressed
            short_nid = nid[:8]
            replacement = f"${node_cfg.name}$"

            replacement_map[nid] = f"{replacement:<{len(nid)}}"
            replacement_map[short_nid] = f"{replacement:<{len(short_nid)}}"
            replacement_map[ipv6] = f"{replacement:<{len(ipv6)}}"
        return replacement_map

    @cached_property
    def _replace_re(self) -> re.Pattern:
        replace_re = "|".join(re.escape(nid) for nid in self._replacement_map)
        ignore_case = f"(?i:{replace_re})"
        return re.compile(ignore_case)

    def _cmd_failed(self) -> None:
        self.failure = True

    def sub_nid_name(self, string: str) -> str:
        """
        Substitute Node-IDs with the corresponding name used in the topology.

        Shortened Node-IDs of length 8
        and the IPv6-addresses of the nodes are also replaced.
        """

        def replace(match: re.Match) -> str:
            matched: str = match.group(0).lower()
            replace_with = self._replacement_map.get(matched, matched)
            return replace_with

        return self._replace_re.sub(replace, string)

    def process_log_file(
        self, input_path: Path, output_path: Path | None = None, encoding: str = "utf-8"
    ) -> Path:
        input_file = Path(input_path)
        output_file = Path(output_path) if output_path else input_file

        # Use a temporary file necessary on overwriting
        temp_file = output_file.with_suffix(output_file.suffix + ".tmp")
        with (
            input_file.open(encoding=encoding, errors="replace") as infile,
            temp_file.open("w", encoding=encoding) as outfile,
        ):
            for line in infile:
                processed_line = self.sub_nid_name(line)
                outfile.write(processed_line)
        temp_file.replace(output_file)
        return output_file

    _pingall_parser = argparse.ArgumentParser()
    _pingall_parser.add_argument(
        "-f", "--failed", action="store_true", help="display only failed pings"
    )
    _pingall_parser.add_argument(
        "-v", "--verbose", action="store_true", help="more verbose pings"
    )
    _pingall_parser.add_argument(
        "-l",
        "--local",
        action="store_true",
        help="ping only nodes on this host (with --cluster)",
    )

    # TODO: support pinging specific and partial node pairs
    @with_argparser(_pingall_parser)
    def do_pingall(self, args: argparse.Namespace) -> None:
        failed = args.failed or self.quiet
        verbose = 2 if args.verbose else 0

        topology = self.test.topology
        conn = topology.component_ids()
        component_sizes = Counter(conn.values())
        # destinations: also the nodes on other hosts, by their configured NodeIP
        destinations = [
            (tid, cfg)
            for tid, cfg in topology.configs()
            if not args.local or topology.is_local(tid)
        ]
        for x in topology.nodes:
            x_tid = topology.tid(x)
            # down links isolate the node: there is no one to ping
            if component_sizes[conn[x_tid]] == 1:
                print(f"{x:>3} is isolated (all its links are down), not pinged")
                continue
            for y_tid, y_cfg in destinations:
                if x_tid == y_tid or conn[x_tid] != conn[y_tid]:
                    continue
                y = y_cfg.name

                if not self.quiet:
                    print(f"Pinging {x:>3} --> {y:>3} ...", end="\r")
                ping_failed = not x.ping(y_cfg.ipv6, packets=1, verbose=verbose)

                if verbose == 0:
                    if ping_failed:
                        print(f"Pinging {x:>3} --> {y:>3} ✗   ", flush=True)
                        self._cmd_failed()
                        continue

                    if not self.quiet:
                        # overwrite line if failed
                        end = "\r" if failed else "\n"
                        print(f"Pinging {x:>3} --> {y:>3} ✓  ", end=end, flush=True)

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

    @staticmethod
    def _add_entry_args(parser: argparse.ArgumentParser) -> None:
        """Adds the type and selector of an entry of the DHT to the parser."""
        types = parser.add_mutually_exclusive_group()
        for flag, entry_type in (
            ("--single", "single"),
            ("--list", "array"),
            ("--dict", "dictionary"),
        ):
            types.add_argument(
                flag,
                dest="entry_type",
                action="store_const",
                const=entry_type,
            )

        selectors = parser.add_mutually_exclusive_group()
        selectors.add_argument(
            "--idx",
            type=int,
            help="index of an element of a list (implies --list)",
        )
        selectors.add_argument(
            "--key",
            dest="identifier",
            help="key of an element of a dictionary (implies --dict)",
        )

    def _entry_args(
        self, args: argparse.Namespace
    ) -> tuple[EntryType | None, Selector] | None:
        """The type and selector of the entry; `None` if they contradict each other.

        The type is inferred from the selector if not given.
        """

        if args.idx is not None:
            implied, selector = "array", args.idx
        elif args.identifier is not None:
            implied, selector = "dictionary", args.identifier
        else:
            return args.entry_type, None

        # check that supplied entry_type matches entry_type implied by selector
        if args.entry_type not in {None, implied}:
            flag = "--idx" if implied == "array" else "--key"
            print(f"ERR: {flag} selects an element of a {_type_name(implied)}")
            self._cmd_failed()
            return None
        return implied, selector

    @property
    def _store_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Store a value in the Distributed Hash Table: a single entry,"
                " or an element of a list or dictionary."
            )
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node to store from",
        )
        parser.add_argument(
            "entry_key",
            metavar="key",
            help="key of the entry",
        )
        parser.add_argument(
            "value",
            help="Value",
        )
        self._add_entry_args(parser)
        parser.add_argument(
            "-l",
            "--lifetime",
            type=int,
            help="requested lifetime in seconds (default: of the DHT module)",
        )
        parser.add_argument(
            "--keep-alive",
            action="store_true",
            help="the node refreshes the entry before it expires",
        )
        return parser

    @with_argparser("_store_parser")
    def do_store(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node
        entry = self._entry_args(args)
        if entry is None:
            return
        entry_type, selector = entry
        entry_type = entry_type or "single"
        if entry_type != "single" and selector is None:
            flag = "--idx" if entry_type == "array" else "--key"
            print(f"ERR: storing in a {_type_name(entry_type)} needs {flag}")
            self._cmd_failed()
            return

        try:
            lifetime = node.dht.store(
                args.entry_key,
                args.value,
                entry_type,
                selector,
                args.lifetime,
                args.keep_alive,
            )
        except DhtError as e:
            self._dht_failed(node, e, args.entry_key, entry_type)
            return
        print(f"Stored {_element_name(args.entry_key, selector)} for {lifetime} s")

    @property
    def _fetch_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Obtain an entry of the Distributed Hash Table, whatever its type,"
                " or an element of it."
            )
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node to start the fetch query",
        )
        parser.add_argument(
            "entry_key",
            metavar="key",
            help="key of the entry",
        )
        self._add_entry_args(parser)
        return parser

    @with_argparser("_fetch_parser")
    def do_fetch(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node
        key = args.entry_key
        entry = self._entry_args(args)
        if entry is None:
            return
        entry_type, selector = entry

        try:
            entry_type, elements = node.dht.get(key, entry_type, selector)
        except DhtError as e:
            if e.not_found:
                print(f"No value with key {_element_name(key, selector)} found!")
                self._cmd_failed()
            else:
                self._dht_failed(node, e, key, entry_type)
            return

        if entry_type == "single" or selector is not None:
            for element_selector, value in elements:
                print(f"{_element_name(key, element_selector)}={value}")
            return
        brackets = "[]" if entry_type == "array" else "{}"
        print(f"{key} ({_type_name(entry_type)}) = {brackets[0]}")
        for element_selector, value in elements:
            print(f"    {element_selector}: {value}")
        print(brackets[1])

    def _dht_failed(
        self,
        node: KIRANode,
        error: DhtError,
        key: str,
        entry_type: EntryType | None,
    ) -> None:
        """Reports a failed call of the DHT.

        Names the actual type on a mismatch.
        """
        self._cmd_failed()
        if error.error == f"{KIRANodeDht.INTERFACE}.Unsupported" and entry_type:
            try:
                actual = node.dht.entry_type(key)
            except DhtError:
                actual = None
            if actual is not None and actual != entry_type:
                print(
                    f"ERR: {key} is a {_type_name(actual)},"
                    f" not a {_type_name(entry_type)}"
                )
                return
        print(f"ERR: {error}")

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

        for path in node.paths_routing_table() or []:
            contact = self.test.topology.nodes.get(path[-1]) or "???"
            path_str = self.test._display_path(path)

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
    def _local_hashtable_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Dumps the entries of the DHT stored locally on a node."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        return parser

    @with_argparser("_local_hashtable_parser")
    def do_local_hashtable(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node

        try:
            entries = node.dht.local_entries()
        except DhtError as e:
            print(f"ERR: {e}")
            self._cmd_failed()
            return
        if not entries:
            print("No entries stored locally.")
        for entry in entries:
            print(f"{entry['key_id']} {entry['entry_type']} ({entry['role']})")
            for element in entry["elements"]:
                selector = element.get("selector") or {}
                name = selector.get("index", selector.get("identifier"))

                prefix = f"[{name}] " if name is not None else ""
                state = "" if element["exists"] else ", deleted"
                revision = element["revision"]

                print(
                    f"    {prefix}revision {revision},"
                    f" {element['size']} B, {element['lifetime_secs']} s left{state}"
                )

    @property
    def _checkup_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(description="Check if node(s) are up.")
        parser.add_argument(
            "node",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        return parser

    @with_argparser("_checkup_parser")
    def do_checkup(self, args: argparse.Namespace) -> None:
        # check all if no node is specified
        if args.node is None:
            all_up = True
            for n in self.test.topology.nodes:
                if n.is_down():
                    print(f"Node {n} is down.")
                    all_up = False
                    self._cmd_failed()
                elif self._dht_down(n):
                    print(f"DHT module of node {n} is down.")
                    all_up = False
                    self._cmd_failed()
            if all_up:
                print("All nodes are up!")

            return

        node: KIRANode = args.node
        if node.is_down():
            print(f"Node {node} is not up")
            self._cmd_failed()
        elif self._dht_down(node):
            print(f"Node {node} is up, but not its DHT module")
            self._cmd_failed()
        else:
            print(f"Node {node} is up")

    def _dht_down(self, node: KIRANode) -> bool:
        """Returns if the DHT module of the node is down although it was started."""
        return self.test.dht_binary is not None and not node.dht.is_up()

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

        next_ip = node.next_ip(kira_ip)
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

        next_hop = node.next_hop(kira_ip)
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
            paths = node.paths_routing_table()
            if paths is None:
                self._cmd_failed()
                return
        else:
            path = node.path(ip.to_path_id())
            if path is None:
                print(f"ERR: Unknown PathIP: {ip}")
                self._cmd_failed()
                return
            paths = [path]

        for path in paths:
            path_str = self.test._display_path(path)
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
        conn = dict(self.test.topology.connected_components())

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

    def _endpoint(self) -> dict[str, Any]:
        """Arguments of an endpoint of physical links: a node or a switch."""
        return {
            "action": StoreEndpoint,
            "topology": self.test.topology,
            "switches": self.test.switches,
        }

    def _cable_parser(
        self, description: str, with_mode: bool = False
    ) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(description=description)
        if with_mode:
            parser.add_argument("mode", choices=["up", "down", "hang"])
        parser.add_argument("x", **self._endpoint(), help="a node or switch")
        parser.add_argument(
            "y",
            nargs="?",
            **self._endpoint(),
            help="the node or switch at the other end; without it all links of x",
        )
        parser.add_argument(
            "--key",
            type=int,
            help="only the Kth of parallel links between x and y (from 0)",
        )
        return parser

    @property
    def _link_parser(self) -> argparse.ArgumentParser:
        return self._cable_parser(
            "Pulls (down), hangs or repairs (up) physical links.", with_mode=True
        )

    @with_argparser("_link_parser")
    def do_link(self, args: argparse.Namespace) -> None:
        self._set_cables(args.x, args.y, args.key, args.mode)

    @property
    def _down_parser(self) -> argparse.ArgumentParser:
        return self._cable_parser(
            "Pulls physical links (e.g. `down k0 k1`, `down k0 s0`, `down s0 s1`):"
            " the ends lose the carrier."
        )

    @with_argparser("_down_parser")
    def do_down(self, args: argparse.Namespace) -> None:
        self._set_cables(args.x, args.y, args.key, "down")

    @property
    def _hang_parser(self) -> argparse.ArgumentParser:
        return self._cable_parser(
            "Hangs physical links: they drop all frames, the ends keep the carrier,"
            " so the nodes notice the failure only by the missing messages."
        )

    @with_argparser("_hang_parser")
    def do_hang(self, args: argparse.Namespace) -> None:
        self._set_cables(args.x, args.y, args.key, "hang")

    @property
    def _up_parser(self) -> argparse.ArgumentParser:
        return self._cable_parser("Repairs pulled or hung physical links.")

    @with_argparser("_up_parser")
    def do_up(self, args: argparse.Namespace) -> None:
        self._set_cables(args.x, args.y, args.key, "up")

    def _endpoint_name(self, tid: T) -> str:
        if tid in self.test.switches:
            return str(tid)
        return self.test.topology.name(tid)

    def _cable_name(self, x: T, y: T, key: int, symbol: str) -> str:
        parallel = sum(1 for other, _, _ in self.test.cables_of(x) if other == y) > 1
        suffix = f" #{key}" if parallel else ""
        x_name, y_name = self._endpoint_name(x), self._endpoint_name(y)
        return f"{x_name:>3} -{symbol}- {y_name:>3}{suffix}"

    def _set_cables(self, x: T, y: T | None, key: int | None, mode: str) -> None:
        if y is None:
            if key is not None:
                print("--key needs the other end y")
                self._cmd_failed()
                return
            cables = self.test.cables_of(x)
        else:
            cables = [
                (other, k, cable)
                for other, k, cable in self.test.cables_of(x)
                if other == y and (key is None or k == key)
            ]
        if not cables:
            self._no_cable(x, y)
            return

        symbol = {"up": "✔", "down": "✗", "hang": "~"}[mode]
        for other, k, cable in cables:
            if mode != "up" and not cable.is_up():
                # pulled or hung already: `up` first to fail it the other way
                state = "hung" if cable.hung() else "down"
                print(f"{self._cable_name(x, other, k, self._symbol(cable))} ({state})")
                continue
            try:
                if mode == "up":
                    cable.up()
                else:
                    cable.down(silent=mode == "hang")
            except (NotImplementedError, RuntimeError) as e:
                print(f"{self._cable_name(x, other, k, '?')}: {e}")
                self._cmd_failed()
                continue
            if not self.quiet:
                print(self._cable_name(x, other, k, symbol))

    def _no_cable(self, x: T, y: T | None) -> None:
        if y is None:
            print(f"{self._endpoint_name(x)} has no links")
        else:
            print(
                f"no link between {self._endpoint_name(x)} and {self._endpoint_name(y)}"
            )
            if self._segment_links(x, y):
                print(
                    "  they share a segment: `block` stops the switch forwarding"
                    " between them"
                )
        counts = Counter(
            self._endpoint_name(other) for other, _, _ in self.test.cables_of(x)
        )
        if counts:
            ends = ", ".join(
                name if n == 1 else f"{name} ({n} links)"
                for name, n in sorted(counts.items())
            )
            print(f"  links of {self._endpoint_name(x)}: {ends}")
        self._cmd_failed()

    def _segment_links(self, x: T, y: T) -> list[SegmentLink]:
        """The ways between the nodes x and y through the segments they share."""
        link = self.test.topology.links.get(x, y)
        if isinstance(link, SegmentLink):
            return [link]
        if isinstance(link, LinkBundle):
            return [li for li in link.links if isinstance(li, SegmentLink)]
        return []

    @property
    def _block_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Lets the switches drop the frames between two members of a segment,"
                " who keep their carrier and hear the others: a partial failure of"
                " the medium."
            )
        )
        parser.add_argument("x", action=StoreNode, node_view=self.test.topology.nodes)
        parser.add_argument("y", action=StoreNode, node_view=self.test.topology.nodes)
        parser.add_argument(
            "--one-way",
            action="store_true",
            help="only the frames from x to y (a unidirectional link)",
        )
        return parser

    @with_argparser("_block_parser")
    def do_block(self, args: argparse.Namespace) -> None:
        self._set_blocked(args, blocked=True)

    @property
    def _unblock_parser(self) -> argparse.ArgumentParser:
        parser = self._block_parser
        parser.description = "Lets the switches forward between two members again."
        return parser

    @with_argparser("_unblock_parser")
    def do_unblock(self, args: argparse.Namespace) -> None:
        self._set_blocked(args, blocked=False)

    def _set_blocked(self, args: argparse.Namespace, blocked: bool) -> None:
        x, y = args.x, args.y
        topology = self.test.topology
        links = self._segment_links(topology.tid(x), topology.tid(y))
        if not links:
            print(f"{x} and {y} share no segment")
            self._cmd_failed()
            return
        sources = [x] if args.one_way else [x, y]
        for link in links:
            for source in sources:
                if blocked:
                    link.block(source)
                else:
                    link.unblock(source)
        if not self.quiet:
            symbol = "✗" if blocked else "✔"
            arrow = "→" if args.one_way else "-"
            print(f"{x:>3} -{symbol}{arrow} {y:>3}")

    @property
    def _switch_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Fails or repairs a switch. down: it loses power, its ports and trunks"
                " the carrier; hang: it stops forwarding, the carrier stays. Its"
                " single links: `down`, `hang` and `up` (e.g. `down k0 s0`)."
            )
        )
        parser.add_argument("switch", choices=[str(t) for t in self.test.switches])
        parser.add_argument("action", choices=["up", "down", "hang"])
        return parser

    @with_argparser("_switch_parser")
    def do_switch(self, args: argparse.Namespace) -> None:
        switch = next(s for t, s in self.test.switches.items() if str(t) == args.switch)
        if args.action == "up":
            switch.up()
        else:
            switch.down(carrier=args.action == "down")
        if not self.quiet:
            print(f"{switch}: {args.action}")

    def do_switches(self, _: str) -> None:
        """Lists the switches with their ports, and the multicast groups the switches
        learned by MLD snooping.
        """
        if not self.test.switches:
            print("no switches")
            return
        for switch in self.test.switches.values():
            state = "up" if switch.is_up() else "down"
            if not switch.is_up() and switch.powered():
                state = "hung"
            print(f"{switch} ({state}):")
            for port in switch.ports.values():
                print(
                    f"  {self._symbol(port)} {port.bridge_ifname:>4}"
                    f" - {port.node}/{port.node_ifname}"
                )
            for trunk in switch.trunks:
                x, y = trunk.switches
                print(f"  {self._symbol(trunk)} trunk {x.tid} - {y.tid}")
            for entry in switch.mdb():
                print(f"  group {entry.get('grp')} at {entry.get('port')}")

    @staticmethod
    def _symbol(cable: Cable) -> str:
        if cable.is_up():
            return "-"
        return "~" if cable.hung() else "✗"

    def _daemon_parser(
        self, description: str, kill: bool = False
    ) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(description=description)
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node (name, NodeId, topology id)",
        )
        if kill:
            parser.add_argument(
                "-k",
                "--kill",
                action="store_true",
                help="kill kirad right away like on a crash, so it can't clean up",
            )
        return parser

    @property
    def _stop_parser(self) -> argparse.ArgumentParser:
        return self._daemon_parser(
            "Stops kirad of the node (links stay up).", kill=True
        )

    @with_argparser("_stop_parser")
    def do_stop(self, args: argparse.Namespace) -> None:
        if not self.test.stop_daemon(args.node, kill=args.kill):
            print(f"{args.node} : ERR kirad did not stop")
            self._cmd_failed()
        elif not self.quiet:
            print(f"{args.node} : kirad stopped")

    @property
    def _start_parser(self) -> argparse.ArgumentParser:
        return self._daemon_parser(
            "Starts kirad of the node again with the same NodeID (e.g., after stop)."
        )

    @with_argparser("_start_parser")
    def do_start(self, args: argparse.Namespace) -> None:
        if args.node.kirad_pids():
            print(f"{args.node} : ERR kirad is already running")
            self._cmd_failed()
        elif not self.test.start_daemon(args.node):
            print(f"{args.node} : ERR kirad did not come up")
            self._cmd_failed()
        elif not self.quiet:
            print(f"{args.node} : kirad started")

    @property
    def _restart_parser(self) -> argparse.ArgumentParser:
        return self._daemon_parser(
            "Restarts kirad of the node with the same NodeID (its state is lost).",
            kill=True,
        )

    @with_argparser("_restart_parser")
    def do_restart(self, args: argparse.Namespace) -> None:
        if not self.test.stop_daemon(args.node, kill=args.kill):
            print(f"{args.node} : ERR kirad did not stop")
            self._cmd_failed()
        elif not self.test.start_daemon(args.node):
            print(f"{args.node} : ERR kirad did not come up")
            self._cmd_failed()
        elif not self.quiet:
            print(f"{args.node} : kirad restarted")

    @property
    def _links_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Lists the physical links (- up, ✗ down, ~ hung) and the pairs of"
                " segment members the switches don't forward between (✗ both ways,"
                " ✗→ one way)."
            )
        )
        parser.add_argument("x", nargs="?", **self._endpoint(), help="a node or switch")
        return parser

    @with_argparser("_links_parser")
    def do_links(self, args: argparse.Namespace) -> None:
        x = args.x
        for (a, b, key), cable in self.test.cables.items():
            if isinstance(cable, ForeignLink):
                continue  # listed by the other hosts
            if x is not None and x not in (a, b):
                continue
            line = self._cable_name(a, b, key, self._symbol(cable))
            if isinstance(cable, VxlanLink):
                line += f" (on host {cable.remote_host})"  # a is the local end
            print(line)
        for link in self._blocked_links():
            a, b = link.nodes
            if x is not None and x not in self._tids(a, b):
                continue
            where = f" (blocked in {link.path.segment})"
            if link.blocked() == {a, b}:
                print(f"{a:>3} -✗- {b:>3}{where}")
            else:
                [source] = link.blocked()
                other = b if source == a else a
                print(f"{source:>3} -✗→ {other:>3}{where}")

    def _tids(self, *nodes: KIRANode) -> list[T]:
        return [self.test.topology.tid(node) for node in nodes]

    def _blocked_links(self) -> list[SegmentLink]:
        links = []
        for _, _, link in self.test.topology.links:
            parts = link.links if isinstance(link, LinkBundle) else [link]
            links += [p for p in parts if isinstance(p, SegmentLink) and p.blocked()]
        return links

    @property
    def _edge_parser(self) -> argparse.ArgumentParser:
        parser = self._links_parser
        parser.description = f"{parser.description} Alias for 'links'."
        return parser

    @with_argparser("_edge_parser")
    def do_edges(self, args: argparse.Namespace) -> None:
        self.do_links(args)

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
            ys_tid = [y_tid for y_tid, _ in self.test.topology.links[x_tid, ...]]

        interfaces_str = ""
        for y_tid in ys_tid:
            node_y = self.test.topology.name(y_tid)
            link = self.test.topology.links[x_tid, y_tid]
            assert isinstance(link, KIRALink)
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
    def _vicinity_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Get information of the node vicinity."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
        )
        return parser

    @with_argparser("_vicinity_parser")
    def do_vicinity(self, args: argparse.Namespace) -> None:  # noqa: PLR0915, PLR0912
        node = args.node
        tid = self.test.topology.tid(node)
        topo_node = self.test.topology.topology_nodes[tid]

        # sort names like `k17` in expected order
        def _srt(name: str) -> tuple[str, int]:
            match = re.match(r"([a-zA-Z]+)(\d+)", name)
            if match:
                alpha, num = match.groups()
                return (alpha, int(num))
            return (name, 0)

        # names, also of nodes on other hosts
        def _sorted(iiter: Iterable[T | NodeID | NodeIP]) -> Iterable[str]:
            return sorted(map(self.test.topology.display, iiter), key=_srt)

        if not self.quiet:
            print("Theoretical Vicinity:")
            buffer = self.imager.image_vicinity(topo_node.tid, dpi=300)
            img = Image.open(buffer)
            img = AutoImage(img)
            img.set_size(height=20)
            img.draw(h_align="left", v_align="top", pad_height=1)

        if not self.quiet:
            print("Vicinity Status:")
            buffer = self.imager.image_node(node, dpi=300)
            img = Image.open(buffer)
            self.current_image = AutoImage(img)
            self.current_image.set_size(height=20)
            self.current_image.draw(h_align="left", v_align="top", pad_height=1)

        unknowns = topo_node.unknown_vicinity(node)
        unknowns = set(unknowns)
        if len(unknowns) != 0:
            dvicinity = node.vicinity()
            print("Discovered Vicinity:")
            if dvicinity is None:
                print("ERR: determining known vicinity.")
                self._cmd_failed()
            else:
                for v in _sorted(set(dvicinity)):
                    print(f"{v:>3}")
                print()

            print("Missing Nodes in the Vicinity Graph:")
            for unknown in _sorted(unknowns):
                print(f"{unknown:>3}")
                self._cmd_failed()
        else:
            print("All vicinity nodes were discovered.")
        print()

        unknown_edges = topo_node.unknown_vicinity_edges(node)
        unknown_edges = set(unknown_edges)
        if len(unknown_edges) != 0:
            print("Unknown Vicinity Edges:")
            self._cmd_failed()
            for u, v in unknown_edges:
                print(f"{u:>3} -?- {v:>3}")
        else:
            print("All edges in the vicinity were discovered.")
        print()

        def _print_fwd_entry(entry: FwdEntry) -> None:
            match entry:
                case NodeIDFwdEntry(n):
                    # fe80::/64 is indicative that forwarding is done using some LL-IP
                    # TODO: print actual LL-IP used
                    print(f"{n.to_node_ip()}/16 -> fe80::/64")
                case NodeIDEncapEntry(n, path):
                    path_ip = path.to_path_ip()
                    path = self.test._display_path(path)  # replace NID with node names

                    print(f"{n.to_node_ip()}/16 -> {path_ip}/16 [ {path} ]")
                case PathIDFwdEntry(path):
                    path_ip = path.to_path_ip()
                    neighbor_ip = path[0].to_node_ip()
                    path = self.test._display_path(path)

                    print(f"{path_ip}/16 -> {neighbor_ip}/16 [ {path} ]")
                case PathIDSwapEntry(in_path, out_path):
                    in_path_ip = in_path.to_path_ip()
                    out_path_ip = out_path.to_path_ip()
                    in_path = self.test._display_path(in_path)
                    out_path = self.test._display_path(out_path)

                    print(
                        f"{in_path_ip}/16 -> {out_path_ip}/16 "
                        f"[ {in_path} -> {out_path} ]"
                    )

        missing_entries = node.missing_vicinity_path_setups()
        if missing_entries is not None:
            missing_entries = list(missing_entries)
            if len(missing_entries) != 0:
                self._cmd_failed()
                print("Missing path setups:")
                for entry in missing_entries:
                    print("  - ", end="")
                    _print_fwd_entry(entry)
            else:
                print("All paths inside the vicinity are setup.")
        else:
            print("ERR: checking on missing path setups.")
            self._cmd_failed()
        print()

        missing_fwd_entries = node.missing_pathsetups_rt()
        if missing_fwd_entries is not None:
            missing_fwd_entries = list(missing_fwd_entries)
            if len(missing_fwd_entries) != 0:
                self._cmd_failed()
                print("Missing paths or nodes setups of Contacts in the Routing Table:")
                for entry in missing_fwd_entries:
                    print("  - ", end="")
                    _print_fwd_entry(entry)

            else:
                print("All paths and nodes of Contacts in the Routing Table are setup.")
        else:
            print("ERR: checking on missing path setups.")
            self._cmd_failed()
        print()

        additional_vicinity = topo_node.additional_vicinity(node)
        additional_vicinity = set(additional_vicinity)
        if len(additional_vicinity) != 0:
            self._cmd_failed()
            print("Additional Vicinity:")
            for additional in _sorted(additional_vicinity):
                print(f"{additional:>3}")
        else:
            print("No unexpected nodes in the vicinity.")
        print()

    @property
    def _check_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Check state of vicinity, routing table and fast-forwarding of nodes."
            )
        )
        parser.add_argument(
            "node",
            nargs="?",
            action=StoreNode,
            node_view=self.test.topology.nodes,
        )
        return parser

    @with_argparser("_check_parser")
    def do_check(self, args: argparse.Namespace) -> None:  # noqa: PLR0915, PLR0912
        node = args.node
        nodes = self.test.topology.nodes if node is None else iter([node])
        fail = False

        # print theoretical topology to aide in judgment of potential breakage
        if not self.quiet:
            buffer = self.imager.image_topology(dpi=100)
            img = Image.open(buffer)
            self.current_image = AutoImage(img)
            self.current_image.set_size(height=20)
            self.current_image.draw(h_align="left", v_align="top", pad_height=1)

        print("Node: v e p r a")
        for node in nodes:
            # TODO: Check for evidence in nftables that all paths are setup
            # TODO: Check if all discovered neighbors of a vicinity node match

            tid = self.test.topology.tid(node)
            topo_node = self.test.topology.topology_nodes[tid]
            unknown_vicinity = topo_node.unknown_vicinity(node)
            unknown_vicinity = next(unknown_vicinity, None) is not None
            if unknown_vicinity:
                fail = True

            unknown_edges = topo_node.unknown_vicinity_edges(node)
            unknown_edges = next(unknown_edges, None) is not None
            if unknown_edges:
                fail = True

            missing_pathsetups = node.missing_vicinity_path_setups()
            if missing_pathsetups is None:
                print(f"{node:<3} ERR determining vicinity paths setup.")
                self._cmd_failed()
                return
            missing_pathsetups = next(missing_pathsetups, None) is not None
            if missing_pathsetups:
                fail = True

            missing_pathsetups_rt = node.missing_pathsetups_rt()
            if missing_pathsetups_rt is None:
                print(f"{node:<3} ERR determining routing table paths setup.")
                self._cmd_failed()
                return
            missing_pathsetups_rt = next(missing_pathsetups_rt, None) is not None
            if missing_pathsetups_rt:
                fail = True

            additional_vicinity = topo_node.additional_vicinity(node)
            try:
                next(additional_vicinity)
                additional_vicinity = True
                fail = True
            except StopIteration:
                additional_vicinity = False

            def _bool_char(b: bool) -> str:
                return "✗" if b else "✔"  # failure is truthy

            print(
                f"{node:<3} : "
                f"{_bool_char(unknown_vicinity)} "
                f"{_bool_char(unknown_edges)} "
                f"{_bool_char(missing_pathsetups)} "
                f"{_bool_char(missing_pathsetups_rt)} "
                f"{_bool_char(additional_vicinity)}",
            )

        if not self.quiet:
            print()
            print("v = Vicinity-Nodes in Vicinty Graph")
            print("e = Edges inside the vicinity radius")
            print("p = Paths inside the vicinity radius setup (nftables, known)")
            print("r = Paths of Contacts inside the Routing Table setup (known)")
            print("a = Additional nodes in Vicinity Graph")
            print("d = DHT module (kira-dht) serves its varlink interface")

        if fail:
            if not self.quiet:
                print()
                print("To further investigate failures type: VICINITY <nid>")
            self._cmd_failed()

    @property
    def _closest_to(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=("Get the closest node to the key ID of a DHT key.")
        )
        parser.add_argument(
            "key",
            type=str,
        )
        return parser

    @with_argparser("_closest_to")
    def do_closest_to(self, args: argparse.Namespace) -> None:
        # the key ID of kira-dht (ADR-0004)
        hash_key = hashlib.shake_256(args.key.encode("utf-8")).digest(NodeID.LENGTH)
        key_int = int.from_bytes(hash_key, byteorder="big")

        print(f"SHAKE-256 Hash: {key_int:0{NodeID.LENGTH}x}")
        print(f"    {key_int:0{NodeID.LENGTH * 8}b}")
        print()

        distances = {
            node: key_int ^ int.from_bytes(node.node_id, byteorder="big")
            for node in self.test.topology.nodes
        }
        distances = sorted(distances.items(), key=lambda i: i[1])

        print("XOR-Distances:")
        for n, d in distances:
            print(f"{n:>3} {d:0{NodeID.LENGTH * 8}b}")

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
        start = topology.topology_nodes[node.node_id].tid

        def emulated() -> dict[str, list]:
            down = [(x, y) for x, y, link in topology.links if link.is_down()]
            graph = nx.restricted_view(topology.topology, [], down)
            return component_topology(graph, node_ids, start)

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
        if not node.kellyd_pids():
            print(f"WARN: no kellyd runs on {node} (start kiratest with --kellyd)")
        print(f"KeLLy GUI of {node}: {self.kelly_gui.url}")

    @property
    def _sleep_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(description=("Sleep for an amount of time."))
        parser.add_argument("seconds", type=int, help="amount to sleep in seconds")
        return parser

    @with_argparser("_sleep_parser")
    def do_sleep(self, args: argparse.Namespace) -> None:
        t_secs = args.seconds
        if t_secs <= 0:
            print("ERR: sleep time must be greater than zero")
            self._cmd_failed()
            return

        if not self.quiet:
            print(f"Sleeping for {t_secs} seconds...")
        time.sleep(t_secs)

    def do_exit(self, arg: str) -> bool:
        "Exit the debug shell"
        _ = arg

        print("Exiting...")
        if self.kelly_gui is not None:
            self.kelly_gui.stop()
            self.kelly_gui = None
        # Kill all processes in the network namespaces
        # to make sure everything is cleaned up

        in_netns = netns.pids(self.test.topology.nodes)
        for node in self.test.topology.nodes:
            node.dht.close()
            node.kirad.close()
            for pid in in_netns[node.id]:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGTERM)

            if self.post_process_log_files:
                self.process_log_file(node.logfile)
                if node.dht_logfile.exists():
                    self.process_log_file(node.dht_logfile)

        # TODO: still partially broken, python processes are not killed for some reason

        self.close()
        return True

    def onecmd(self, line: str) -> bool:
        """Intercept command execution to catch and display unhandled exceptions."""
        try:
            return super().onecmd(line)
        except Exception as e:
            print(f"Error: {e}")
            traceback.print_exc()
            self._cmd_failed()
            return False  # Return False to keep the loop running

    def cmdloop(self, intro: Any | None = None) -> None:
        try:
            super().cmdloop(intro)
        except KeyboardInterrupt:
            self.do_exit("")

    # ----- record and playback -----

    def do_record(self, arg: str) -> None:
        "Save future commands to filename:  RECORD <file_name.cmd>"
        self.file = open(arg, "w")  # noqa: SIM115

    def do_playback(self, arg: str) -> None:
        "Playback commands from a file:  PLAYBACK <file_name.cmd>"
        self.close()
        with open(arg) as f:
            self.cmdqueue.extend(f.read().splitlines())

    def precmd(self, line: str) -> str:
        if self.file and "playback" not in line:
            print(line, file=self.file)
        if self.print_cmd:
            print(line)
        self.current_image = None
        return line

    def close(self) -> None:
        if self.file:
            self.file.close()
            self.file = None
