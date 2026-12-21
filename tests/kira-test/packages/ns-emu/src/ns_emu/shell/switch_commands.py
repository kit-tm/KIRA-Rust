from __future__ import annotations

import argparse
from typing import TYPE_CHECKING

from ns_emu.shell.argparse_support import with_argparser
from ns_emu.shell.symbols import cable_symbol

if TYPE_CHECKING:
    from ns_emu.network import Network


class SwitchCommands:
    """Commands of a `NetworkShell` on the switches: `switch` and `switches`."""

    network: Network
    quiet: bool

    @property
    def _switch_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Fails or repairs a switch. down: it loses power, its ports and trunks"
                " the carrier; hang: it stops forwarding, the carrier stays. Its"
                " single links: `down`, `hang` and `up` (e.g. `down k0 s0`)."
            )
        )
        parser.add_argument("switch", choices=[str(t) for t in self.network.switches])
        parser.add_argument("action", choices=["up", "down", "hang"])
        return parser

    @with_argparser("_switch_parser")
    def do_switch(self, args: argparse.Namespace) -> None:
        switch = next(
            s for t, s in self.network.switches.items() if str(t) == args.switch
        )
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
        if not self.network.switches:
            print("no switches")
            return
        for switch in self.network.switches.values():
            state = "up" if switch.is_up() else "down"
            if not switch.is_up() and switch.powered():
                state = "hung"
            print(f"{switch} ({state}):")
            for port in switch.ports.values():
                print(
                    f"  {cable_symbol(port)} {port.bridge_ifname:>4}"
                    f" - {port.node}/{port.node_ifname}"
                )
            for trunk in switch.trunks:
                x, y = trunk.switches
                print(f"  {cable_symbol(trunk)} trunk {x.tid} - {y.tid}")
            for entry in switch.mdb():
                print(f"  group {entry.get('grp')} at {entry.get('port')}")
