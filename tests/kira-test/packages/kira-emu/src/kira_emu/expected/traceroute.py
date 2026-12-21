from __future__ import annotations

from collections.abc import Callable
from typing import TYPE_CHECKING

from kira_common.domain import KiraIP, NodeIP, PathIP

if TYPE_CHECKING:
    from kira_emu.domain.topology import KIRATopology
    from kira_emu.node import KIRANode


class Traceroute:
    """Follows a packet through the forwarding tables of the nodes, as the ground
    truth of where the network delivers it.

    `remote_host` names the host emulating a node of another host of a cluster.
    """

    def __init__(
        self, topology: KIRATopology, remote_host: Callable[[NodeIP], str | None]
    ) -> None:
        self.topology = topology
        self.remote_host = remote_host

    def follow(  # noqa: PLR0911,PLR0912,PLR0915
        self, start: KIRANode, dest: KIRANode, maxhops: int = 50, verbose: bool = False
    ) -> bool | None:
        """
        Follows the forwarding tables of the nodes from `start` to `dest`.

        The packet carries a stack of destination IPs: the NodeIP of `dest` at the
        bottom and on top of it the PathIPs of the path segments it is forwarded on.

        Returns None if the packet is forwarded to a node on another host, whose
        forwarding tables can't be followed from here.
        """
        current_hop = start
        current_ip = current_hop.node_id.to_node_ip()

        dst_hop = dest
        dst_ip = dst_hop.node_id.to_node_ip()
        stack: list[KiraIP] = [dst_ip]

        def log(action: str) -> None:
            if verbose:
                print(f"{current_hop:<3} : {action}")

        if verbose:
            print(f"Tracerouting from {current_hop} to {dst_ip} ({dst_hop}):")

        hc = 0
        while hc <= maxhops:
            # process the stack until the packet leaves the node
            while True:
                top = stack[-1]
                if isinstance(top, PathIP):
                    # PathIPs on arriving packets are swapped or popped
                    next_ip = current_hop.forwarding.next_ip(top)
                    if next_ip is None:
                        log(f"ERR unknown  : {top}")
                        return False
                    if next_ip == current_ip:
                        # end of the path segment
                        stack.pop()
                        log(f"POP  Path-ID : {top} --> {stack[-1]}")
                        continue
                    path_str = self.topology.display_path(
                        current_hop.reported.path(next_ip.to_path_id())  # type: ignore -- PathIP
                    )
                    log(f"SWAP Path-ID : {top} --> {next_ip} ({path_str})")
                    stack[-1] = next_ip
                    break

                if top == current_ip:
                    if len(stack) == 1:
                        log("ACK")
                        return True
                    log(f"ERR : unexpected encapsulation of own NodeIP: {stack}")
                    return False

                # overlay hop: encapsulate with the PathIPs of the path segments
                labels = current_hop.forwarding.encap_labels(top)
                if labels is None:
                    log(f"ERR unknown  : {top}")
                    return False
                for label in reversed(labels):
                    path_str = self.topology.display_path(
                        current_hop.reported.path(label.to_path_id())
                    )
                    log(f"PUSH Path-ID : {label} ({path_str})")
                    stack.append(label)
                break

            next_ip = current_hop.forwarding.next_hop(stack[-1])
            if next_ip is None:
                print(f"{current_hop:<3} : ERR : Can't determine next ip")
                return False
            next_hop = self.topology.nodes.get(next_ip)
            if next_hop is None and (host := self.remote_host(next_ip)) is not None:
                log(
                    f"FORWARD to {self.topology.display(next_ip)} on host {host},"
                    " not traced further"
                )
                return None
            if next_hop is None:
                print(
                    f"{current_hop:<3} : ERR :"
                    f"Can't determine next hop based on IPv6: {next_ip}"
                )
                return False

            if current_hop != next_hop:
                hc += 1
                log(f"FORWARD to {next_hop}")

            current_hop = next_hop
            current_ip = next_ip

        # maxhop limit reached
        if verbose:
            print(f"{current_hop:<3} : HLIMIT = {maxhops} reached")
        return False
