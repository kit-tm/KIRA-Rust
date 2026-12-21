from __future__ import annotations

import contextlib
import logging
import os
import pathlib
import signal
import time
from abc import ABC, abstractmethod
from subprocess import Popen
from typing import TYPE_CHECKING, ClassVar

from ns_emu import netns

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode

logger = logging.getLogger(__name__)

# abstract sockets are scoped per network namespace, so every node has its own
KIRAD_VARLINK = "unix:@edu.kit.tm.telematics.kira"
DHT_VARLINK = "unix:@edu.kit.tm.telematics.kira.dht"


class Service(ABC):
    """A daemon of a node, started in the node's namespace.

    Its processes are those running the binary it was last started from (the binary
    may have any name), otherwise those whose command is `command`.
    """

    command: ClassVar[str]

    def __init__(self, node: KIRANode) -> None:
        self.node = node
        self.binary: pathlib.Path | None = None

    @property
    @abstractmethod
    def logfile(self) -> pathlib.Path: ...

    def environment(self) -> dict[str, str]:
        """The environment of the daemon: that of kiratest, plain logs and the
        variables of `variables`.
        """
        env = os.environ.copy()
        env["RUST_LOG_STYLE"] = "never"
        env["NO_COLOR"] = "1"
        env["RUST_LOG"] = env.get("RUST_LOG", "info")
        env["RUST_BACKTRACE"] = "1"
        return env | self.variables(env)

    def variables(self, env: dict[str, str]) -> dict[str, str]:
        """The variables of the daemon on top of the environment `env`."""
        _ = env
        return {}

    @abstractmethod
    def shell_command(self, binary: pathlib.Path, args: list[str]) -> str:
        """The shell command that runs the daemon."""

    def start(self, binary: pathlib.Path, *args: str, append: bool = False) -> Popen:
        """Starts the daemon. With `append`, its log file is continued (e.g., on a
        restart) instead of truncated.
        """
        self.binary = binary.resolve()
        with open(self.logfile, "a" if append else "w") as f:
            if append:
                f.write(f"\n===== {self.command} of {self.node} restarted =====\n\n")
                f.flush()
            return self.node.exec(
                self.shell_command(binary, list(args)),
                logfile=f,
                env_vars=self.environment(),
            )

    def select(self, pids: list[int]) -> list[int]:
        """The processes of the daemon among the processes in the namespace."""
        selected = []
        for pid in pids:
            try:
                if self.binary is not None:
                    exe = os.readlink(f"/proc/{pid}/exe")
                    # the binary may have been replaced since it was started
                    matches = exe.removesuffix(" (deleted)") == str(self.binary)
                else:
                    comm = pathlib.Path(f"/proc/{pid}/comm").read_text().strip()
                    matches = comm == self.command
            except OSError:
                continue  # already terminated
            if matches:
                selected.append(pid)
        return selected

    def pids(self) -> list[int]:
        return self.select(netns.pids([self.node])[self.node.id])

    def stop(self, timeout: float = 5.0, kill: bool = False) -> bool:
        """Stops the daemon, killing it if it doesn't terminate within `timeout`.

        With `kill`, it is killed right away like on a crash, so it can't clean up.
        Returns if it is not running anymore.
        """
        signals = (signal.SIGKILL,) if kill else (signal.SIGTERM, signal.SIGKILL)
        for sig in signals:
            for pid in self.pids():
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, sig)
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                if not self.pids():
                    return True
                time.sleep(0.1)
            logger.warning(f"{self.command} of {self.node} did not stop on {sig.name}")
        return not self.pids()
