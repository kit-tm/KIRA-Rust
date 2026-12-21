import pathlib
import shlex

from kira_emu.services.rust_service import DHT_VARLINK, KIRAD_VARLINK, RustService


class DhtService(RustService):
    """The DHT module (kira-dht) of the node.

    It follows kirad of the node on its own, also across restarts of kirad. Its other
    options can be set by the `KIRA_DHT_*` environment variables.
    """

    command = "kira-dht"

    @property
    def logfile(self) -> pathlib.Path:
        return self.host.logfile.with_suffix(".dht.log")

    def variables(self, env: dict[str, str]) -> dict[str, str]:
        _ = env
        return {"KIRA_DHT_KIRAD": KIRAD_VARLINK, "KIRA_DHT_VARLINK": DHT_VARLINK}

    def shell_command(self, binary: pathlib.Path, args: list[str]) -> str:
        return shlex.join([str(binary), *args]) + " && exit"
