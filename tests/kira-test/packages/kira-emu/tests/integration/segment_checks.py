"""Checks of the neighbors and routes of kirad, for tests of segments and of parallel
links (`test_switch.py`, `test_multilink.py`, `test_switch_snooping.py`).
"""

import json
import time
from collections.abc import Callable

from kira_emu.emulation.link import KIRALink
from kira_emu.emulation.node import KIRANode
from kira_emu.emulation.test import KIRATest

# kirad notices a link that fails without carrier loss (behind a switch) only by the
# missing messages of the neighbor: it probes a neighbor not heard for 30 s, and hears
# its hellos every 15 to 45 s; a link repaired so is noticed with the next hello
SILENT_FAILURE_GRACE_SECS = 50.0


def failure_grace(links: list[KIRALink]) -> float:
    """Seconds kirad needs in addition to notice the failure or repair of the links,
    if one of them fails silently (see `KIRALink.fails_silently`).
    """
    return SILENT_FAILURE_GRACE_SECS if any(li.fails_silently() for li in links) else 0


def wait_until(predicate: Callable[[], bool], timeout: float) -> float | None:
    """Seconds until `predicate` holds, None if it doesn't within `timeout`."""
    start = time.monotonic()
    while True:
        if predicate():
            return time.monotonic() - start
        if time.monotonic() - start >= timeout:
            return None
        time.sleep(0.25)


def neighbors(node: KIRANode, state: str | None = "bidirectional") -> set[str]:
    """NodeIDs (hex) of the node's underlay neighbors, empty if kirad doesn't answer."""
    table = node.kirad.underlay_neighbor_table(state=state)
    return set() if table is None else {n["id"] for n in table["neighbors"]}


def expected_neighbors(test: KIRATest, node: KIRANode) -> set[str]:
    """NodeIDs of the node's neighbors in the topology over links up."""
    tid = test.topology.tid(node)
    return {
        test.topology.nodes[other].node_id.hex()
        for other, link in test.topology.links[tid, ...]
        if link.is_up()
    }


def knows_neighbors(test: KIRATest) -> bool:
    return all(
        neighbors(node) == expected_neighbors(test, node)
        for node in test.topology.nodes
    )


def ifindex(node: KIRANode, ifname: str) -> int:
    out = node.ip("-j", "link", "show", "dev", ifname).stdout
    return json.loads(out)[0]["ifindex"]


def route(node: KIRANode, destination: KIRANode) -> tuple[str, str] | None:
    """The interface and gateway (empty if none) of the kernel's route from node to
    the NodeIP of destination, None without a route.
    """
    out = node.ip(
        "-j", "-6", "route", "get", str(destination.node_id.to_node_ip()), check=False
    ).stdout
    routes = json.loads(out or "[]")
    if not routes or routes[0].get("type") == "unreachable":
        return None
    return routes[0].get("dev", ""), routes[0].get("gateway", "")


def route_dev(node: KIRANode, destination: KIRANode) -> str | None:
    """The interface of the kernel's route from node to the NodeIP of destination."""
    found = route(node, destination)
    return None if found is None else found[0]


def route_changes(
    pairs: list[tuple[KIRANode, KIRANode]], duration: float, interval: float = 0.2
) -> dict[tuple[str, str], list]:
    """The routes between the pairs that changed within `duration` seconds, with
    the sequence of routes seen (sampled every `interval` seconds).
    """
    seen: dict[tuple[KIRANode, KIRANode], list] = {
        pair: [route(*pair)] for pair in pairs
    }
    deadline = time.monotonic() + duration
    while time.monotonic() < deadline:
        time.sleep(interval)
        for pair, history in seen.items():
            current = route(*pair)
            if current != history[-1]:
                history.append(current)
    return {
        (str(x), str(y)): history
        for (x, y), history in seen.items()
        if len(history) > 1
    }
