"""The programs and kernel support of the host the emulation needs.

`kiratest` warns about the missing ones before it starts the emulation, the integration
tests refuse to start without them: otherwise the tests fail in ways that look like bugs
of KIRA, e.g. every PathID lookup fails without `nft`.
"""

from pathlib import Path

from kira_common.domain import forwarding_mode
from ns_emu.requirements import iproute2, kernel_module, program

# Topologies up to this many nodes stay within the default neighbor table limits.
NEIGHBOR_CHECK_MIN_NODES = 50
# The neighbor table limits of the host; only the initial network namespace has them.
NEIGHBOR_SYSCTLS = Path("/proc/sys/net/ipv6/neigh/default")
RAISE_NEIGHBOR_LIMITS = (
    "sudo sysctl -w net.ipv6.neigh.default.gc_thresh1=8192"
    " net.ipv6.neigh.default.gc_thresh2=65536"
    " net.ipv6.neigh.default.gc_thresh3=131072"
)


def missing(forwarding: str | None = None, cluster: bool = False) -> list[str]:
    """Returns why the host can't run the emulation, one message per missing piece.

    `forwarding` is the forwarding mode of kirad (`gre` or `srv6`), by default the
    configured one; `cluster` adds what emulations spanning several hosts need.
    """
    forwarding = forwarding or forwarding_mode()
    problems = [
        *program("ping", "iputils", "the reachability checks"),
        *program("curl", "curl", "the REST API of kellyd"),
        *iproute2(),
    ]
    if forwarding == "srv6":
        problems += program("bpftool", "bpftool", "reading the eBPF PathID tables")
    else:
        problems += program("nft", "nftables", "reading the nftables PathID tables")
        problems += kernel_module("ip6_gre", "the GRE tunnels of kirad")
    if cluster:
        problems += kernel_module("vxlan", "the links between the hosts")
    return problems


def neighbor_limits(
    nodes: int, interface_ends: int, sysctls: Path = NEIGHBOR_SYSCTLS
) -> list[str]:
    """Warns if the host's neighbor table may be too small for a topology of more than
    NEIGHBOR_CHECK_MIN_NODES nodes with `interface_ends` ends of links.

    All network namespaces share the table, limited by `gc_thresh3` of the initial
    namespace; every interface needs about two entries, its neighbor and
    kirad's multicast group `ff12::6b69:7261`.
    Beyond the limit, kirad's sends fail with `EINVAL` and the network doesn't converge
    (README.md, "Large topologies").
    """
    if nodes <= NEIGHBOR_CHECK_MIN_NODES:
        return []
    needed = 2 * interface_ends
    try:
        limit = int((sysctls / "gc_thresh3").read_text())
    except FileNotFoundError:
        return [
            f"{nodes} nodes need about {needed} neighbor entries, but the limit of the"
            " host can't be read in this network namespace: check"
            " net.ipv6.neigh.default.gc_thresh3 on the host, and if it is lower, raise"
            f" the limits: {RAISE_NEIGHBOR_LIMITS}"
        ]
    if limit >= needed:
        return []
    return [
        f"{nodes} nodes need about {needed} neighbor entries, more than the host allows"
        f" (net.ipv6.neigh.default.gc_thresh3 = {limit}): kirad's sends will fail and"
        f" the network won't converge. Raise the limits: {RAISE_NEIGHBOR_LIMITS}"
    ]
