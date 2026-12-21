from __future__ import annotations

import argparse
from collections import Counter
from collections.abc import Hashable
from typing import TYPE_CHECKING

from ns_emu.cluster import ForeignCable, VxlanCable
from ns_emu.shell.argparse_support import with_argparser
from ns_emu.shell.symbols import cable_symbol

if TYPE_CHECKING:
    from ns_emu.network import Network


class CableCommands:
    """Commands of a `NetworkShell` on the cables: `link`, `down`, `hang`, `up` and
    `links`.

    Subclasses add to them by `no_cable_hint` and `more_links`.
    """

    # provided by NetworkShell (see there)
    network: Network
    quiet: bool

    def no_cable_hint(self, x: Hashable, y: Hashable) -> str | None:
        """A hint when x and y have no cable between them."""
        _ = x, y
        return None

    def more_links(self, x: Hashable | None) -> list[str]:
        """Further lines of `links` (of x, if given)."""
        _ = x
        return []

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

    def _cable_name(self, x: Hashable, y: Hashable, key: int, symbol: str) -> str:
        parallel = sum(1 for other, _, _ in self.network.cables_of(x) if other == y) > 1
        suffix = f" #{key}" if parallel else ""
        x_name, y_name = self.endpoint_name(x), self.endpoint_name(y)
        return f"{x_name:>3} -{symbol}- {y_name:>3}{suffix}"

    def _set_cables(
        self, x: Hashable, y: Hashable | None, key: int | None, mode: str
    ) -> None:
        if y is None:
            if key is not None:
                print("--key needs the other end y")
                self._cmd_failed()
                return
            cables = self.network.cables_of(x)
        else:
            cables = [
                (other, k, cable)
                for other, k, cable in self.network.cables_of(x)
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
                print(f"{self._cable_name(x, other, k, cable_symbol(cable))} ({state})")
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

    def _no_cable(self, x: Hashable, y: Hashable | None) -> None:
        if y is None:
            print(f"{self.endpoint_name(x)} has no links")
        else:
            print(
                f"no link between {self.endpoint_name(x)} and {self.endpoint_name(y)}"
            )
            hint = self.no_cable_hint(x, y)
            if hint is not None:
                print(f"  {hint}")
        counts = Counter(
            self.endpoint_name(other) for other, _, _ in self.network.cables_of(x)
        )
        if counts:
            ends = ", ".join(
                name if n == 1 else f"{name} ({n} links)"
                for name, n in sorted(counts.items())
            )
            print(f"  links of {self.endpoint_name(x)}: {ends}")
        self._cmd_failed()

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
        for (a, b, key), cable in self.network.cables.items():
            if isinstance(cable, ForeignCable):
                continue  # listed by the other hosts
            if x is not None and x not in (a, b):
                continue
            line = self._cable_name(a, b, key, cable_symbol(cable))
            if isinstance(cable, VxlanCable):
                line += f" (on host {cable.remote_host})"  # a is the local end
            print(line)
        for line in self.more_links(x):
            print(line)

    @property
    def _edge_parser(self) -> argparse.ArgumentParser:
        parser = self._links_parser
        parser.description = f"{parser.description} Alias for 'links'."
        return parser

    @with_argparser("_edge_parser")
    def do_edges(self, args: argparse.Namespace) -> None:
        self.do_links(args)
