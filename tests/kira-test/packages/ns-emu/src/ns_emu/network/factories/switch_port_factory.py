from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.netns import Veth
from ns_emu.network.factories.cable_factory import CableFactory
from ns_emu.network.switch_port import SwitchPort
from ns_emu.topology import Port

if TYPE_CHECKING:
    from ns_emu.network.network import Network
    from ns_emu.topology import Edge


class SwitchPortFactory(CableFactory):
    """The cable of a host emulated here to a switch: a veth pair from the host to a
    port of the bridge, which doesn't take part in IPv6.
    """

    def accepts(self, network: Network, edge: Edge) -> bool:
        x, y = edge.ends()
        return (network.is_local_host(x) and y in network.switches) or (
            network.is_local_host(y) and x in network.switches
        )

    def create(self, network: Network, edge: Edge) -> SwitchPort:
        node, switch_tid = edge.ends()
        if node in network.switches:
            node, switch_tid = switch_tid, node
        port = Port(node, switch_tid, edge.key)
        switch = network.switches[switch_tid]
        segment = network.segment_of(switch_tid)
        fallback = (
            f"s{network.segment_index(segment)}p{segment.segment.ports.index(port)}"
        )
        node_if = network.names.host_port(node, switch_tid, edge.key, fallback)
        bridge_if = network.names.bridge_side(switch.ns, "p")
        veth = Veth(network.hosts[node], node_if, switch.ns, bridge_if)
        network.plan.add_veth(veth)
        network.plan.add_bridge_port(switch.ns, bridge_if)
        cable = SwitchPort(port, network.hosts[node], switch, veth)
        switch.ports[port] = cable
        segment.ports[port] = cable
        return cable
