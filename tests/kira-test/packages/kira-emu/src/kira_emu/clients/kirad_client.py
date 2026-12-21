from __future__ import annotations

import contextlib
import logging
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Any

import varlink
from kira_common.domain import (
    NodeID,
)

from kira_emu.clients.unix_socket import connect_in_netns
from kira_emu.clients.varlink_service import VarlinkService

logger = logging.getLogger(__name__)


@dataclass(eq=False)
class KiradClient(VarlinkService):
    """
    Access to kirad of the node via its northbound varlink interface.

    NodeIDs are hexadecimal strings in the replies.
    """

    INTERFACE = "edu.kit.tm.telematics.kira"
    ADDRESS = "unix:@edu.kit.tm.telematics.kira"
    # requests wait for R²/KAD, which may be busy while the network converges
    TIMEOUT = 10.0

    def call(self, method: str, **params: Any) -> dict[str, Any] | None:
        """Calls a method of the interface and returns the parameters of the reply.

        Returns None if the call fails, e.g. if kirad isn't running.
        """
        try:
            return self._call(method, self.TIMEOUT, **params)
        except (OSError, varlink.VarlinkError) as e:
            logger.debug(f"{self.node}: {method} of kirad failed: {e}")
            return None

    def node_id(self) -> NodeID | None:
        """The NodeID of kirad, None if it doesn't answer."""
        reply = self.call("GetNodeId")
        return None if reply is None else NodeID.fromhex(reply["node_id"])

    def node_info(self) -> dict[str, Any] | None:
        """The node and how KIRA is configured on it (`GetNodeInfo`), None if kirad
        doesn't answer.

        Has the `node_id`, the `address` (NodeIP), the `node_ip_prefix`,
        `path_ip_prefix` and `key_ip_prefix` (e.g. `fc00::/16`) and whether the node
        routes packets to KeyIPs (`key_routing`).
        """
        return self.call("GetNodeInfo")

    def routing_table(self) -> dict[str, Any] | None:
        """The routing table of kirad (`GetRoutingTable`), None if it doesn't answer.

        `root`, `bucket_size`, `buckets` with their `index`, `ranges`, `full`
        and `contacts`, and the `protected` contacts. A contact has its `id`,
        `valid`, `uln` and its `path` (without this node, ending with the contact;
        empty without path).
        """
        reply = self.call("GetRoutingTable")
        return None if reply is None else reply["routing_table"]

    def underlay_neighbor_table(
        self, state: str | None = None, interface_id: int | None = None
    ) -> dict[str, Any] | None:
        """The underlay neighbor table of kirad (`GetUnderlayNeighborTable`), None if
        it doesn't answer.

        Has the `state_seq_nr` of the node and the `neighbors` with their `id`,
        `interface_id`, `connection_id` and the `state` of the link (`tentative` or
        `bidirectional`). Only the neighbors with the link in `state` and on the
        interface `interface_id` are included, if given.
        """
        filters = {"state": state, "interface_id": interface_id}
        reply = self.call(
            "GetUnderlayNeighborTable",
            **{name: value for name, value in filters.items() if value is not None},
        )
        return None if reply is None else reply["underlay_neighbor_table"]

    def key_route(self, key: NodeID) -> dict[str, Any] | None:
        """Where the forwarding tier of kirad routes packets to the KeyIP of `key`
        (`KeyRoute`), None if kirad doesn't answer.

        Has the `target`: `local` or `via` with the `subnet` (`prefix` and `length`)
        of keys containing the key, and for `via` the `contact` the packets are
        forwarded to, or `unroutable`.
        """
        reply = self.call("KeyRoute", key=key.hex())
        return None if reply is None else reply["key_route"]

    @contextlib.contextmanager
    def monitor(
        self,
        contacts: bool = False,
        buckets: bool = False,
        underlay: bool = False,
        initial: bool = True,
        timeout: float = 10.0,
    ) -> Iterator[Iterator[dict[str, Any]]]:
        """Subscribes to the changes of kirad's routing state (`MonitorRoutingTable`),
        on a connection of its own, which is closed on exit.

        Yields the notifications selected by `contacts`, `buckets` and `underlay`.
        Each has exactly one of `contact`, `routing_table`, `bucket` and
        `underlay_neighbor_table`. With `initial`, the current state comes first.
        Waiting longer than `timeout` seconds for a notification raises
        `TimeoutError`.
        """
        sock = connect_in_netns(
            self.node, self.ADDRESS.removeprefix("unix:").replace("@", "\0", 1)
        )
        try:
            sock.settimeout(timeout)
            interface = self._client.open(self.INTERFACE, connection=sock)
            notifications = interface.MonitorRoutingTable(
                initial=initial,
                contacts=contacts,
                buckets=buckets,
                underlay=underlay,
                _more=True,
            )
            yield (
                {field: value for field, value in n.items() if value is not None}
                for n in notifications
            )
        finally:
            sock.close()

    def vicinity_graph(self) -> dict[str, Any] | None:
        """The vicinity graph of kirad (`GetVicinityGraph`), None if it doesn't answer.

        Has the `root` (this node) and the `nodes` including the root, with their `id`,
        `distance` from the root, `observed_ssn`, `synced_ssn` and `neighbors`.
        """
        reply = self.call("GetVicinityGraph")
        return None if reply is None else reply["vicinity_graph"]
