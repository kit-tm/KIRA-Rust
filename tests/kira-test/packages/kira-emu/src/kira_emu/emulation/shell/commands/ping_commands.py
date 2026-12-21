from __future__ import annotations

import argparse
from collections import Counter

from ns_emu.shell import with_argparser


class PingCommands:
    """`pingall`: pings between all nodes."""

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
        conn = self.test.logical.component_ids()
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
