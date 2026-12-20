"""Network namespaces and veth links of the emulated nodes.

The namespaces are pinned in `/var/run/netns` like with `ip netns add`, so `ip netns
exec`, `ip -n` and `nsenter` work on them. The setup is batched: one `ip -batch` creates
all namespaces, one creates all veth pairs with their ends already in the namespaces,
and one per namespace brings its interfaces up. Commands are run in a namespace by
entering it in the calling thread (`setns`) and starting them from there, unlike
`ip netns exec`, which creates a mount namespace with a copy of the whole mount table
for every command and gets slower with every pinned namespace.

Nothing else is configured: IPv6 link-local addresses come with the link, kirad
assigns its NodeIP itself, and DAD is left at the kernel default.
"""

from __future__ import annotations

import contextlib
import json
import logging
import os
import pathlib
import re
import subprocess
import time
from collections.abc import Iterable, Iterator
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Any

logger = logging.getLogger(__name__)

NETNS_DIR = pathlib.Path("/var/run/netns")

# longest interface name Linux allows (IFNAMSIZ - 1)
MAX_IFNAME_LEN = 15
_IFNAME_RE = re.compile(r"[A-Za-z0-9_.-]+")

# threads that configure namespaces in parallel: the kernel serializes most of the
# work (RTNL), more threads only contend for it (measured with 3000 namespaces)
_WORKERS = min(8, os.cpu_count() or 1)


class NetnsError(RuntimeError):
    pass


class Namespace:
    """A named network namespace pinned in `/var/run/netns`."""

    def __init__(self, ns_id: str) -> None:
        self.id = ns_id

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
            return _run(["ip", *args], check=check)

    def run(
        self, *args: str, stdin: str | None = None, check: bool = True
    ) -> subprocess.CompletedProcess:
        """Runs the command (e.g. `nft`, `bridge`) in the namespace, with `stdin`."""
        with self.entered():
            return _run(list(args), check=check, stdin=stdin)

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


@dataclass(frozen=True)
class Veth:
    """A veth pair from interface `if_x` in `ns_x` to `if_y` in `ns_y`."""

    ns_x: Namespace
    if_x: str
    ns_y: Namespace
    if_y: str

    def ends(self) -> tuple[tuple[Namespace, str], tuple[Namespace, str]]:
        return (self.ns_x, self.if_x), (self.ns_y, self.if_y)

    def set_up(self, up: bool) -> None:
        state = "up" if up else "down"
        for ns, ifname in self.ends():
            ns.ip("link", "set", "dev", ifname, state)


def valid_ifname(name: str) -> bool:
    return len(name) <= MAX_IFNAME_LEN and _IFNAME_RE.fullmatch(name) is not None


def ip_batch(commands: Iterable[str], ns: Namespace | None = None) -> None:
    """Runs the `ip` commands (without the leading `ip`) in one process.

    Stops at the first failing command and raises with the error of `ip`.
    """
    script = "".join(f"{cmd}\n" for cmd in commands)
    if not script:
        return
    args = ["ip", "-batch", "-"]
    if ns is None:
        proc = subprocess.run(
            args, input=script, text=True, capture_output=True, check=False
        )
    else:
        with ns.entered():
            proc = subprocess.run(
                args, input=script, text=True, capture_output=True, check=False
            )
    if proc.returncode != 0:
        where = f" in namespace {ns.id}" if ns is not None else ""
        raise NetnsError(f"ip -batch failed{where}: {proc.stderr.strip()}")


def create(namespaces: Iterable[Namespace]) -> None:
    """Creates and pins the namespaces (see `bring_up` for their loopback)."""
    ip_batch(f"netns add {ns.id}" for ns in namespaces)


def delete(namespaces: Iterable[Namespace]) -> None:
    """Deletes the namespaces, which removes their interfaces as well.

    Namespaces that don't exist anymore are skipped.
    """
    existing = [ns for ns in namespaces if ns.pin.exists()]
    if not existing:
        return
    script = "".join(f"netns del {ns.id}\n" for ns in existing)
    # -force: continue after namespaces deleted meanwhile
    proc = subprocess.run(
        ["ip", "-force", "-batch", "-"],
        input=script,
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0:
        logger.warning(f"Deleting namespaces: {proc.stderr.strip()}")


def connect(veths: Iterable[Veth]) -> None:
    """Creates the veth pairs, with each end in its namespace and still down.

    In one process: parallel batches only contend for the RTNL lock.
    """
    ip_batch(
        f"link add {v.if_x} netns {v.ns_x.id} type veth"
        f" peer name {v.if_y} netns {v.ns_y.id}"
        for v in veths
    )


def bring_up(interfaces: dict[Namespace, list[str]]) -> None:
    """Sets the loopback and the given interfaces of each namespace up.

    With one `ip -batch` per namespace, run in parallel.
    """
    for_each(
        list(interfaces),
        lambda ns: ip_batch(
            (f"link set dev {i} up" for i in ["lo", *interfaces[ns]]), ns
        ),
    )


def wait_ipv6_ready(
    interfaces: dict[Namespace, list[str]], timeout: float = 10.0
) -> list[str]:
    """Waits until IPv6 is configured on the interfaces, i.e., they have a multicast
    route.

    The kernel configures IPv6 on a veth only after both ends are up and it has
    processed the carrier change, asynchronously. Until then, joining a multicast
    group without naming the interface fails, which kirad does on startup.
    Returns the interfaces (`<namespace>/<interface>`) still not ready after `timeout`.
    """
    deadline = time.monotonic() + timeout

    def wait(ns: Namespace) -> list[str]:
        pending = set(interfaces[ns])
        while pending:
            routes = ns.ip("-j", "-6", "route", "show", "table", "local").stdout
            pending -= {
                r.get("dev")
                for r in json.loads(routes or "[]")
                if r.get("type") == "multicast"
            }
            if not pending or time.monotonic() >= deadline:
                break
            time.sleep(0.05)
        return [f"{ns.id}/{ifname}" for ifname in sorted(pending)]

    with ThreadPoolExecutor(max_workers=_WORKERS) as pool:
        return [i for pending in pool.map(wait, list(interfaces)) for i in pending]


def for_each[N: Namespace](namespaces: list[N], func: Any) -> None:
    """Calls `func(ns)` for the namespaces in parallel and raises the first error."""
    with ThreadPoolExecutor(max_workers=_WORKERS) as pool:
        for _ in pool.map(func, namespaces):
            pass


def pids(namespaces: Iterable[Namespace]) -> dict[str, list[int]]:
    """The processes in each of the namespaces, by namespace id.

    Scans `/proc` once for all namespaces, unlike `ip netns pids` for each.
    """
    by_inode: dict[int, str] = {}
    result: dict[str, list[int]] = {}
    for ns in namespaces:
        result[ns.id] = []
        inode = ns.inode()
        if inode is not None:
            by_inode[inode] = ns.id
    if not by_inode:
        return result
    for entry in os.scandir("/proc"):
        if not entry.name.isdigit():
            continue
        try:
            inode = os.stat(f"/proc/{entry.name}/ns/net").st_ino
        except OSError:
            continue  # terminated or a kernel thread
        ns_id = by_inode.get(inode)
        if ns_id is not None:
            result[ns_id].append(int(entry.name))
    return result


def _run(
    args: list[str], check: bool = True, stdin: str | None = None
) -> subprocess.CompletedProcess:
    proc = subprocess.run(
        args, input=stdin, text=True, capture_output=True, check=False
    )
    if check and proc.returncode != 0:
        raise NetnsError(f"{' '.join(args)} failed: {proc.stderr.strip()}")
    return proc
