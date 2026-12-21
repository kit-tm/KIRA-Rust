import pathlib
import shutil
import subprocess
import sys
import time

from ns_emu.host import Service


class Sleep(Service):
    command = "sleep"

    @property
    def logfile(self) -> pathlib.Path:
        return pathlib.Path("/dev/null")

    def shell_command(self, binary: pathlib.Path, args: list[str]) -> str:
        return f"exec {binary} {' '.join(args)}"


class FakeHost:
    """A host whose processes are those started here, run without a namespace."""

    def __init__(self) -> None:
        self.processes: list[subprocess.Popen] = []

    def exec(self, cmd: str, env_vars: dict, logfile: object) -> subprocess.Popen:
        p = subprocess.Popen(cmd, shell=True, env=env_vars, stdout=logfile)
        self.processes.append(p)
        return p

    def pids(self) -> list[int]:
        return [p.pid for p in self.processes if p.poll() is None]


def test_processes_are_found_by_command_then_by_binary_and_stopped():
    host = FakeHost()
    # not cat or the like: BusyBox runs them and sleep from the same binary
    other = subprocess.Popen([sys.executable, "-c", "input()"], stdin=subprocess.PIPE)
    host.processes.append(other)
    sleep = Sleep(host)  # pyright: ignore[reportArgumentType]
    assert sleep.pids() == []

    p = sleep.start(pathlib.Path(shutil.which("sleep") or "sleep"), "60")
    # the shell replaces itself by sleep
    deadline = time.monotonic() + 5
    while sleep.pids() != [p.pid] and time.monotonic() < deadline:
        time.sleep(0.01)
    assert sleep.pids() == [p.pid]

    assert sleep.stop(timeout=5)
    p.wait(timeout=5)
    assert sleep.pids() == []
    assert other.poll() is None, "only the processes of the service are stopped"
    other.kill()
    other.wait()
