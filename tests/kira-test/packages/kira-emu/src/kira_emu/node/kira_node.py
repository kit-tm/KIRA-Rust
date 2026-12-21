from __future__ import annotations

import logging
import os
import pathlib
import sys
from collections.abc import Callable
from functools import cached_property
from ipaddress import IPv6Address
from subprocess import PIPE, Popen
from typing import Any

from kira_common.domain import NodeID, NodeIP
from kira_common.node_config import NodeConfig
from ns_emu.netns import Namespace

from kira_emu.clients import DhtClient, DnsClient, KellyClient, KiradClient
from kira_emu.node.daemons import Daemons
from kira_emu.node.forwarding import Forwarding
from kira_emu.node.path_setups import PathSetups
from kira_emu.node.reported_state import ReportedState

logger = logging.getLogger(__name__)


class KIRANode(Namespace):
    """An emulated node: kirad and its companion daemons in a network namespace of
    its own.

    Its parts: the daemons (`daemons`), the clients of their interfaces (`kirad`,
    `dht`, `dns`, `api`), its forwarding (`forwarding`) and what kirad reports
    (`reported`, `path_setups`).
    """

    ENV_LOG_PATH = "KIRAD_LOG_PATH"

    def __init__(self, config: NodeConfig, ns_id: str) -> None:
        super().__init__(ns_id)
        self.name = config.name
        self.config: NodeConfig = config
        # whether kirad routes packets to KeyIPs (key-based routing)
        self.key_routing = True
        self._node_id: NodeID | None = None
        # the NodeIP of the node with a link-local address, set by the test when a
        # neighbor can't be told by its route (several neighbors on one interface)
        self.link_local_owner: Callable[[IPv6Address], NodeIP | None] | None = None
        self.daemons = Daemons(self)
        self.forwarding = Forwarding(self)
        self.reported = ReportedState(self)
        self.path_setups = PathSetups(self)

    def exec(
        self, cmd: str, env_vars: dict | None = None, logfile: Any = None
    ) -> Popen:
        """
        Execute a shell command in the node's namespace.
        """
        if env_vars is None:
            env_vars = os.environ.copy()
        if logfile is None:
            logger.debug("No logfile provided, using stdout")
        return self.popen(
            cmd,
            shell=True,
            env=env_vars,
            stdout=logfile,
            stderr=logfile,
        )

    @cached_property
    def api(self) -> KellyClient:
        return KellyClient(self)

    @cached_property
    def dht(self) -> DhtClient:
        return DhtClient(self)

    @cached_property
    def kirad(self) -> KiradClient:
        return KiradClient(self)

    @cached_property
    def dns(self) -> DnsClient:
        return DnsClient(self)

    @cached_property
    def logfile(self) -> pathlib.Path:
        """The log of kirad; the other daemons log next to it."""
        raw_log_path = os.environ.get(self.ENV_LOG_PATH)
        if raw_log_path is None:
            log_path = pathlib.Path("log").resolve()
        else:
            log_path = pathlib.Path(raw_log_path).resolve()
        log_path.mkdir(parents=True, exist_ok=True)
        return log_path / f"{self:02}.log"

    def is_up(self) -> bool:
        """Returns if kirad answers on its varlink interface (`GetNodeId`)."""
        return self.kirad.node_id() is not None

    def is_down(self) -> bool:
        return not self.is_up()

    def ping(
        self,
        destination_address: IPv6Address | str,
        preload: int = 1,
        packets: int = 5,
        verbose: int = 2,
        timeout: int = 1,
    ) -> bool:
        # overwrite ping to support timeout
        dst_addr = str(destination_address)
        if verbose not in [0, 1, 2]:
            raise ValueError(
                f"Verbose parameter value is {verbose}. It should be 0, 1 or 2."
            )

        if verbose == 2:  # noqa: PLR2004
            print()
            print(f"=== PING from {self.name} to {dst_addr} ===")
            print()

        p = self.exec(
            f"ping -l {preload} -c {packets} -W {timeout} {dst_addr}",
            logfile=sys.stdout if verbose else PIPE,
        )
        status = p.wait() == 0

        if verbose == 1:
            print()
            if status is True:
                print(f"SUCCESS : === PING from {self.name} to {dst_addr} ===")
            elif status is False:
                print(f"FAILURE: === PING from {self.name} to {dst_addr} ===")
            print()

        return status

    @property
    def node_id(self) -> NodeID:
        # cache NodeID of running KIRA instance
        if self._node_id is not None:
            return self._node_id

        # WARNING: Restarting KIRA daemon with different ID
        # will result in outdated information
        self._node_id = self.kirad.node_id()
        return self._node_id or self.config.node_id

    def __format__(self, fmt: str) -> str:
        return f"{self.name:{fmt}}"

    def __str__(self) -> str:
        return self.name

    def __eq__(self, other: Any) -> bool:
        return isinstance(other, KIRANode) and self.name == other.name

    def __hash__(self) -> int:
        return hash(self.name)
