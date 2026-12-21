from __future__ import annotations

import contextlib
import os
import re
import signal
import socket
from collections.abc import Hashable
from functools import cached_property
from pathlib import Path

from ns_emu import netns
from ns_emu.shell import CableCommands, NetworkShell, SwitchCommands, init_argparser

from kira_emu.emulation.imager import KIRAImager
from kira_emu.emulation.kelly_gui import KellyGuiProxy
from kira_emu.emulation.shell.commands.block_commands import BlockCommands
from kira_emu.emulation.shell.commands.check_commands import CheckCommands
from kira_emu.emulation.shell.commands.daemon_commands import DaemonCommands
from kira_emu.emulation.shell.commands.dht_commands import DhtCommands
from kira_emu.emulation.shell.commands.kelly_commands import KellyCommands
from kira_emu.emulation.shell.commands.node_commands import NodeCommands
from kira_emu.emulation.shell.commands.ping_commands import PingCommands
from kira_emu.emulation.shell.commands.routing_commands import RoutingCommands
from kira_emu.emulation.shell.commands.vicinity_commands import VicinityCommands
from kira_emu.emulation.shell.util import resolve_node
from kira_emu.emulation.test import KIRATest

RED = "\x01\033[91m\x02"
GREEN = "\x01\033[92m\x02"
YELLOW = "\x01\033[93m\x02"
BLUE = "\x01\033[94m\x02"

BOLD = "\x01\033[1m\x02"
RESET = "\x01\033[0m\x02"


@init_argparser
class KiraShell[T](
    PingCommands,
    NodeCommands,
    DhtCommands,
    RoutingCommands,
    CheckCommands,
    VicinityCommands,
    BlockCommands,
    DaemonCommands,
    KellyCommands,
    CableCommands,
    SwitchCommands,
    NetworkShell,
):
    """The shell of kiratest: the commands on the network of ns-emu and those on
    kirad, each group a mixin (see `commands`).
    """

    def __init__(
        self,
        test: KIRATest[T],
        unshared: bool = False,
        post_process_log_files: bool = False,
    ) -> None:
        super().__init__(test.network)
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

    def endpoint_name(self, tid: Hashable) -> str:
        if tid in self.test.switches:
            return str(tid)
        return self.test.topology.name(tid)

    def resolve_endpoint(self, name: str) -> Hashable:
        """A switch by its label, a node by its name, NodeID or NodeIP."""
        switch = next((s for s in self.test.switches if str(s) == name), None)
        if switch is not None:
            return switch
        return self.test.topology.tid(resolve_node(self.test.topology.nodes, name))

    intro = (
        "Welcome to the debug shell of NeST-Test. "
        "Type help or ? to list commands, exit to quit.\n"
    )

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
                if node.daemons.dht.logfile.exists():
                    self.process_log_file(node.daemons.dht.logfile)

        # TODO: still partially broken, python processes are not killed for some reason

        return super().do_exit(arg)
