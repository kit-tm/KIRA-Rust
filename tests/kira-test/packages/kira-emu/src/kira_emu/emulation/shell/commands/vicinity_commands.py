from __future__ import annotations

import argparse
import re
from collections.abc import Hashable, Iterable

from kira_common.domain import NodeID, NodeIP
from kira_common.domain.forwarding import (
    FwdEntry,
    NodeIDEncapEntry,
    NodeIDFwdEntry,
    PathIDFwdEntry,
    PathIDSwapEntry,
)
from ns_emu.shell import with_argparser
from PIL import Image
from term_image.image import AutoImage

from kira_emu.emulation.shell.util import StoreNode


class VicinityCommands:
    """`vicinity`: the vicinity of a node, compared with what its kirad knows."""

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
        topo_node = self.test.logical.vicinity(tid)

        # sort names like `k17` in expected order
        def _srt(name: str) -> tuple[str, int]:
            match = re.match(r"([a-zA-Z]+)(\d+)", name)
            if match:
                alpha, num = match.groups()
                return (alpha, int(num))
            return (name, 0)

        # names, also of nodes on other hosts
        def _sorted(iiter: Iterable[Hashable | NodeID | NodeIP]) -> Iterable[str]:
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

        unknowns = topo_node.unknown_nodes(node)
        unknowns = set(unknowns)
        if len(unknowns) != 0:
            dvicinity = node.reported.vicinity()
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

        unknown_edges = topo_node.unknown_edges(node)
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
                    # replace NID with node names
                    path = self.test.topology.display_path(path)

                    print(f"{n.to_node_ip()}/16 -> {path_ip}/16 [ {path} ]")
                case PathIDFwdEntry(path):
                    path_ip = path.to_path_ip()
                    neighbor_ip = path[0].to_node_ip()
                    path = self.test.topology.display_path(path)

                    print(f"{path_ip}/16 -> {neighbor_ip}/16 [ {path} ]")
                case PathIDSwapEntry(in_path, out_path):
                    in_path_ip = in_path.to_path_ip()
                    out_path_ip = out_path.to_path_ip()
                    in_path = self.test.topology.display_path(in_path)
                    out_path = self.test.topology.display_path(out_path)

                    print(
                        f"{in_path_ip}/16 -> {out_path_ip}/16 "
                        f"[ {in_path} -> {out_path} ]"
                    )

        missing_entries = node.path_setups.missing_vicinity_path_setups()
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

        missing_fwd_entries = node.path_setups.missing_pathsetups_rt()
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

        additional_vicinity = topo_node.additional_nodes(node)
        additional_vicinity = set(additional_vicinity)
        if len(additional_vicinity) != 0:
            self._cmd_failed()
            print("Additional Vicinity:")
            for additional in _sorted(additional_vicinity):
                print(f"{additional:>3}")
        else:
            print("No unexpected nodes in the vicinity.")
        print()
