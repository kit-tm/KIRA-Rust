import os

from ns_emu.host import Service

# abstract sockets are scoped per network namespace, so every node has its own
KIRAD_VARLINK = "unix:@edu.kit.tm.telematics.kira"
DHT_VARLINK = "unix:@edu.kit.tm.telematics.kira.dht"


class RustService(Service):
    """A daemon of KIRA written in Rust, with plain logs and backtraces."""

    def environment(self) -> dict[str, str]:
        env = os.environ.copy()
        env["RUST_LOG_STYLE"] = "never"
        env["NO_COLOR"] = "1"
        env["RUST_LOG"] = env.get("RUST_LOG", "info")
        env["RUST_BACKTRACE"] = "1"
        return env | self.variables(env)
