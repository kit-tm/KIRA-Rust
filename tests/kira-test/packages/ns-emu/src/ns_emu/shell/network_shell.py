from __future__ import annotations

import argparse
import time
import traceback
from argparse import ArgumentTypeError
from cmd import Cmd
from collections.abc import Hashable
from typing import TYPE_CHECKING, Any

from ns_emu.shell.argparse_support import with_argparser
from ns_emu.shell.store_endpoint import StoreEndpoint

if TYPE_CHECKING:
    from ns_emu.network import Network


class NetworkShell(Cmd):
    """The base of shells over an emulated network: running commands, scripts
    (`set -e` and `set -x` by `exit_on_failure` and `print_cmd`), recording and
    playback.

    Command groups are mixins (e.g. `CableCommands`) that the shell class is composed
    of. Hosts and switches are named by their label; subclasses name them otherwise
    by `endpoint_name` and `resolve_endpoint`.
    """

    file = None
    failure = False  # a command failed
    exit_on_failure = False  # set -e
    print_cmd = False  # set -x
    quiet = False

    def __init__(self, network: Network) -> None:
        super().__init__()
        self.network = network
        self.current_image: Any = None

    def endpoint_name(self, tid: Hashable) -> str:
        """The name of a host or switch in the output."""
        return str(tid)

    def resolve_endpoint(self, name: str) -> Hashable:
        """The topology id of the host or switch with the name."""
        tid = next((t for t in self.network.topology.graph if str(t) == name), None)
        if tid is None:
            raise ArgumentTypeError(f"Unknown host or switch: {name}")
        return tid

    def _endpoint(self) -> dict[str, Any]:
        """Arguments of an argument naming a host or a switch."""
        return {"action": StoreEndpoint, "resolve": self.resolve_endpoint}

    def _cmd_failed(self) -> None:
        self.failure = True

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

    def do_exit(self, arg: str) -> bool:
        "Exit the shell"
        _ = arg
        self.close()
        return True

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
