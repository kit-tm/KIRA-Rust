from __future__ import annotations

import logging
import os
import sys
from ipaddress import IPv6Address
from subprocess import PIPE, Popen
from typing import Any

from ns_emu.netns import Namespace, pids

logger = logging.getLogger(__name__)


class Host(Namespace):
    """An emulated host: a network namespace that runs programs.

    Subclasses add the software of a host (e.g. its daemons); the network creates
    them through the namespace factory of its `HostBuilder`.
    """

    def __init__(self, ns_id: str, name: str | None = None) -> None:
        super().__init__(ns_id)
        self.name = name if name is not None else ns_id

    def __str__(self) -> str:
        return self.name

    def __format__(self, fmt: str) -> str:
        return f"{self.name:{fmt}}"

    def exec(
        self, cmd: str, env_vars: dict | None = None, logfile: Any = None
    ) -> Popen:
        """Runs a shell command in the host's namespace, with the environment of
        this process unless `env_vars` are given, its output to `logfile`.
        """
        if env_vars is None:
            env_vars = os.environ.copy()
        if logfile is None:
            logger.debug("No logfile provided, using stdout")
        return self.popen(
            cmd,
            shell=True,
            env=env_vars,
            stdout=logfile,
            stderr=logfile,
        )

    def pids(self) -> list[int]:
        """The processes in the host's namespace."""
        return pids([self])[self.id]

    def ping(
        self,
        destination_address: IPv6Address | str,
        preload: int = 1,
        packets: int = 5,
        verbose: int = 2,
        timeout: int = 1,
    ) -> bool:
        """Whether the destination answers pings (`verbose`: 0 quiet, 1 the result,
        2 the output of ping as well).
        """
        dst_addr = str(destination_address)
        if verbose not in [0, 1, 2]:
            raise ValueError(
                f"Verbose parameter value is {verbose}. It should be 0, 1 or 2."
            )

        if verbose == 2:  # noqa: PLR2004
            print()
            print(f"=== PING from {self.name} to {dst_addr} ===")
            print()

        p = self.exec(
            f"ping -l {preload} -c {packets} -W {timeout} {dst_addr}",
            logfile=sys.stdout if verbose else PIPE,
        )
        status = p.wait() == 0

        if verbose == 1:
            print()
            if status:
                print(f"SUCCESS : === PING from {self.name} to {dst_addr} ===")
            else:
                print(f"FAILURE: === PING from {self.name} to {dst_addr} ===")
            print()

        return status
