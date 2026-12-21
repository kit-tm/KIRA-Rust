import os
import pathlib

from ns_emu.host import Service

from kira_emu.services.rust_service import KIRAD_VARLINK


class KellydService(Service):
    """kellyd of the node, connected to kirad's varlink interface."""

    command = "kellyd"

    @property
    def logfile(self) -> pathlib.Path:
        return self.host.logfile.with_name(f"{self.host:02}-kellyd.log")

    def environment(self) -> dict[str, str]:
        env = os.environ.copy()
        env["NO_COLOR"] = "1"
        env["RUST_LOG"] = env.get("KELLY_LOG", "info")
        return env

    def shell_command(self, binary: pathlib.Path, args: list[str]) -> str:
        return f"'{binary}' --kirad '{KIRAD_VARLINK}' {' '.join(args)} && exit"
