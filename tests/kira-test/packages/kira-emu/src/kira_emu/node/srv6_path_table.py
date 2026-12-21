from __future__ import annotations

import json
import logging
import sys
from ipaddress import IPv6Address
from subprocess import PIPE
from typing import TYPE_CHECKING, Any

from kira_common.domain import KiraIP, PathIP

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode

logger = logging.getLogger(__name__)

# eBPF program and map of the SRv6 forwarding (see kira-forwarding-common)
EBPF_INGRESS_PROGRAM = "kira_ingress"
EBPF_PATH_TABLE = "PATH_TABLE"
EBPF_ACTION_SWAP = 1
EBPF_ACTION_END = 2


class Srv6PathTable:
    """The eBPF map with the PathIPs a node handles in SRv6 forwarding."""

    def __init__(self, node: KIRANode) -> None:
        self.node = node
        self._map: int | None = None

    def _map_id(self) -> int | None:
        """
        Returns the id of the eBPF map with the PathIPs handled by this node
        (SRv6 forwarding) or None if it can't be determined.

        The map belongs to the eBPF program attached to the node's interfaces.
        """
        if self._map is not None:
            return self._map

        def bpftool(args: str) -> Any:
            p = self.node.exec(f"bpftool -j {args}", logfile=PIPE)
            stdout, _ = p.communicate()
            if p.returncode != 0:
                return None
            return json.loads(stdout.decode("utf-8"))

        attachments = bpftool("net show") or []
        prog_ids = {
            prog["prog_id"]
            for netns in attachments
            for prog in netns.get("tc", [])
            if prog.get("name") == EBPF_INGRESS_PROGRAM
        }
        for prog_id in prog_ids:
            prog = bpftool(f"prog show id {prog_id}") or {}
            for map_id in prog.get("map_ids", []):
                bpf_map = bpftool(f"map show id {map_id}") or {}
                if bpf_map.get("name") == EBPF_PATH_TABLE:
                    self._map = map_id
                    return map_id
        return None

    def next_ip(self, ip: PathIP) -> KiraIP | None:
        """Looks up the PathIP in the eBPF map of the SRv6 forwarding."""
        map_id = self._map_id()
        if map_id is None:
            logger.error(f"eBPF path table of node {self.node} not found")
            return None

        key = " ".join(f"{byte:02x}" for byte in ip.packed)
        p = self.node.exec(
            f"bpftool -j map lookup id {map_id} key hex {key}", logfile=PIPE
        )
        stdout, stderr = p.communicate()
        if p.returncode != 0:
            # usually the element doesn't exist
            error = (stdout + stderr).decode("utf-8").strip()
            logger.debug(f"{ip} unknown to node {self.node}: {error}")
            return None

        # value: kind (u32), outgoing PathIP
        value = bytes(int(byte, 16) for byte in json.loads(stdout)["value"])
        kind = int.from_bytes(value[:4], sys.byteorder)
        if kind == EBPF_ACTION_SWAP:
            return PathIP(IPv6Address(value[4:20]))
        if kind == EBPF_ACTION_END:
            # end of the path segment, like the translation to the own NodeIP with GRE
            return self.node.node_id.to_node_ip()

        logger.error(f"{ip} on node {self.node}: unknown action {kind}")
        return None
