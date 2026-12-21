"""Batched commands on many namespaces at once (see the package documentation)."""

from __future__ import annotations

import json
import logging
import os
import subprocess
import time
from collections.abc import Iterable
from concurrent.futures import ThreadPoolExecutor
from typing import Any

from ns_emu.netns.errors import NetnsError
from ns_emu.netns.namespace import Namespace
from ns_emu.netns.veth import Veth

logger = logging.getLogger(__name__)

# threads that configure namespaces in parallel: the kernel serializes most of the
# work (RTNL), more threads only contend for it (measured with 3000 namespaces)
_WORKERS = min(8, os.cpu_count() or 1)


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
