from __future__ import annotations

import argparse
import hashlib

from kira_common.domain import NodeID
from ns_emu.shell import with_argparser
from PIL import Image
from term_image.image import AutoImage

from kira_emu.emulation.shell.util import StoreNode
from kira_emu.node import KIRANode


class CheckCommands:
    """Checks of the nodes against the expected topology: `checkup`, `check` and
    `closest_to`.
    """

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
            topo_node = self.test.logical.vicinity(tid)
            unknown_vicinity = topo_node.unknown_nodes(node)
            unknown_vicinity = next(unknown_vicinity, None) is not None
            if unknown_vicinity:
                fail = True

            unknown_edges = topo_node.unknown_edges(node)
            unknown_edges = next(unknown_edges, None) is not None
            if unknown_edges:
                fail = True

            missing_pathsetups = node.path_setups.missing_vicinity_path_setups()
            if missing_pathsetups is None:
                print(f"{node:<3} ERR determining vicinity paths setup.")
                self._cmd_failed()
                return
            missing_pathsetups = next(missing_pathsetups, None) is not None
            if missing_pathsetups:
                fail = True

            missing_pathsetups_rt = node.path_setups.missing_pathsetups_rt()
            if missing_pathsetups_rt is None:
                print(f"{node:<3} ERR determining routing table paths setup.")
                self._cmd_failed()
                return
            missing_pathsetups_rt = next(missing_pathsetups_rt, None) is not None
            if missing_pathsetups_rt:
                fail = True

            additional_vicinity = topo_node.additional_nodes(node)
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
