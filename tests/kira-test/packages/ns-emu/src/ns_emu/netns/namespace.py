from __future__ import annotations

import contextlib
import os
import pathlib
import subprocess
from collections.abc import Iterator
from typing import Any

from ns_emu.netns.process import run_command

NETNS_DIR = pathlib.Path("/var/run/netns")


class Namespace:
    """A named network namespace pinned in `/var/run/netns`."""

    def __init__(self, ns_id: str) -> None:
        self.id = ns_id

    def __str__(self) -> str:
        return self.id

    @property
    def pin(self) -> pathlib.Path:
        return NETNS_DIR / self.id

    @contextlib.contextmanager
    def entered(self) -> Iterator[None]:
        """Moves the calling thread into the namespace for the duration of the block.

        Processes started in the block (`subprocess`) run in the namespace, and
        `/proc/sys/net` shows its sysctls. Other threads are not affected.
        """
        own = os.open("/proc/thread-self/ns/net", os.O_RDONLY | os.O_CLOEXEC)
        try:
            fd = os.open(self.pin, os.O_RDONLY | os.O_CLOEXEC)
            try:
                os.setns(fd, os.CLONE_NEWNET)
            finally:
                os.close(fd)
            try:
                yield
            finally:
                os.setns(own, os.CLONE_NEWNET)
        finally:
            os.close(own)

    def popen(self, cmd: str | list[str], **kwargs: Any) -> subprocess.Popen:
        """Starts the command in the namespace, with the arguments of `Popen`."""
        with self.entered():
            return subprocess.Popen(cmd, **kwargs)

    def ip(self, *args: str, check: bool = True) -> subprocess.CompletedProcess:
        """Runs `ip <args>` in the namespace.

        Not with `ip -n`, which creates a mount namespace like `ip netns exec`.
        """
        with self.entered():
            return run_command(["ip", *args], check=check)

    def run(
        self, *args: str, stdin: str | None = None, check: bool = True
    ) -> subprocess.CompletedProcess:
        """Runs the command (e.g. `nft`, `bridge`) in the namespace, with `stdin`."""
        with self.entered():
            return run_command(list(args), check=check, stdin=stdin)

    def set_sysctls(self, values: dict[str, str | int]) -> None:
        """Sets the sysctls (e.g. `net.ipv4.ip_forward`) of the namespace.

        Not from several threads at once: writers of sysctls like `forwarding` retry
        until they get the RTNL lock, which made parallel writes 15 times slower.
        """
        with self.entered():
            for name, value in values.items():
                path = pathlib.Path("/proc/sys", *name.split("."))
                path.write_text(f"{value}\n")

    def inode(self) -> int | None:
        """Identifies the namespace among `/proc/<pid>/ns/net`, None if it's gone."""
        try:
            return self.pin.stat().st_ino
        except OSError:
            return None
