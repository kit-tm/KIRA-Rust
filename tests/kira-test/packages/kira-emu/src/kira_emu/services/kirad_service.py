from __future__ import annotations

import pathlib
from subprocess import Popen
from typing import TYPE_CHECKING

from kira_common.domain import ENV_NO_KEY_ROUTING

from kira_emu.services.rust_service import KIRAD_VARLINK, RustService

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode

# directory for the message statistics of kirad (`<node>.json`, see kira_emu.stats)
ENV_STATS_DIR = "KIRA_STATS_DIR"


class KiradService(RustService):
    """kirad of the node, with its configured NodeID."""

    command = "kirad"

    host: KIRANode

    def __init__(self, host: KIRANode) -> None:
        super().__init__(host)
        # e.g. `perf record ...`, kept for restarts
        self.wrapper: str | None = None

    @property
    def logfile(self) -> pathlib.Path:
        return self.host.logfile

    def variables(self, env: dict[str, str]) -> dict[str, str]:
        variables = {"KIRAD_VARLINK": KIRAD_VARLINK}
        # message statistics of kirad (STATS_INTERVAL is passed through as well)
        stats_dir = env.get(ENV_STATS_DIR)
        if stats_dir:
            stats_path = pathlib.Path(stats_dir).resolve()
            stats_path.mkdir(parents=True, exist_ok=True)
            variables["BENCH_PATH"] = str(stats_path / f"{self.host:02}.json")
        # also overrides a variable set for kiratest
        variables[ENV_NO_KEY_ROUTING] = "false" if self.host.key_routing else "true"
        return variables

    def shell_command(self, binary: pathlib.Path, args: list[str]) -> str:
        wrapper = f"{self.wrapper} -- " if self.wrapper else ""
        # the shell is replaced by kirad (or the wrapper)
        node_id = self.host.config.node_id
        return f"exec {wrapper}'{binary}' --root-id '{node_id}' {' '.join(args)}"

    def start(
        self,
        binary: pathlib.Path,
        *args: str,
        append: bool = False,
        wrapper: str | None = None,
    ) -> Popen:
        """Starts kirad, run by `wrapper` if given (e.g. `perf record ...`)."""
        self.wrapper = wrapper
        return super().start(binary, *args, append=append)
