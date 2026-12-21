from collections.abc import Hashable
from dataclasses import dataclass

from ns_emu.cluster.cluster_host import ClusterHost


@dataclass(frozen=True)
class CrossLink:
    """A link between a node on this host and a node on another host."""

    local_tid: Hashable
    remote_tid: Hashable
    remote_host: ClusterHost
    vni: int
