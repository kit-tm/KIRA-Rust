"""Stopping the daemons of many hosts at once."""

from __future__ import annotations

import contextlib
import logging
import os
import pathlib
import signal
import time
from collections.abc import Iterable
from typing import TYPE_CHECKING

from ns_emu import netns

if TYPE_CHECKING:
    from ns_emu.host.service import Service

logger = logging.getLogger(__name__)


def is_running(pid: int) -> bool:
    """Returns if the process exists and is not a zombie."""
    try:
        stat = pathlib.Path(f"/proc/{pid}/stat").read_text()
    except OSError:
        return False
    # the state follows the command name, which is in parentheses
    return stat.rpartition(")")[2].split()[0] != "Z"


def stop_services(services: Iterable[Service], timeout: float = 10.0) -> bool:
    """Stops the services, killing those still running after `timeout`.

    All are signalled at once after one scan of the processes of their hosts, so the
    time doesn't grow with the number of hosts. Returns if none is running anymore.
    """
    services = list(services)
    hosts = list({id(s.host): s.host for s in services}.values())
    in_netns = netns.pids(hosts)
    pids = [pid for s in services for pid in s.select(in_netns[s.host.id])]
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for pid in pids:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sig)
        deadline = time.monotonic() + timeout
        while (pids := [p for p in pids if is_running(p)]) and (
            time.monotonic() < deadline
        ):
            time.sleep(0.1)
        if not pids:
            break
        logger.warning(f"{len(pids)} daemons did not stop on {sig.name}")
    return not pids
