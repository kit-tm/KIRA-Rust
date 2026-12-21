import pathlib
import shlex

from kira_emu.services.rust_service import DHT_VARLINK, KIRAD_VARLINK, RustService


class DnsService(RustService):
    """The DNS resolver (kira-dns) of the node.

    It registers the node under its DNS name and resolves the names of the zone at
    `[::1]:53`, via kira-dht of the node. Its other options can be set by the
    `KIRA_DNS_*` environment variables.
    """

    command = "kira-dns"

    @property
    def logfile(self) -> pathlib.Path:
        return self.host.logfile.with_suffix(".dns.log")

    def variables(self, env: dict[str, str]) -> dict[str, str]:
        _ = env
        return {
            "KIRA_DNS_KIRAD": KIRAD_VARLINK,
            "KIRA_DNS_DHT": DHT_VARLINK,
            "KIRA_DNS_ZONE": self.host.dns.zone,
        }

    def shell_command(self, binary: pathlib.Path, args: list[str]) -> str:
        # each node needs its own name as all nodes share the same hostname
        cmd = [str(binary), "--name", self.host.dns.name, *args]
        return shlex.join(cmd) + " && exit"
