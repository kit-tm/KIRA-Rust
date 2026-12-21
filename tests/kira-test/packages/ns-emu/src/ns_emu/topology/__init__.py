"""The physical topology of an emulated network: hosts, switches and cables.

A topology is a networkx graph, usually read from GML. A node with `switch 1` is an
L2 switch (a Linux bridge), every other node a host. Edges are cables: between two
hosts a veth pair, between a host and a switch a switch port, between two switches a
trunk that joins them to one segment (one L2 broadcast domain). A graph with
`multigraph 1` may have parallel cables, told apart by their keys.

Optional attributes of a switch configure its bridge (times in seconds):

- `snooping 0|1`: MLD snooping (default 0, like an unmanaged switch)
- `querier 0|1`: the bridge sends MLD queries itself
- `query_interval`, `query_response_interval`, `membership_interval`,
  `querier_interval`, `startup_query_interval`, `last_member_interval`

What a node is decides its `NodeKind`, and `TopologyRule`s reject topologies that
can't be emulated; both are passed to `PhysicalTopology`, so new kinds of nodes and
new constraints need no change of it.
"""

from ns_emu.topology.bridge_options import SWITCH_KEY, bridge_options
from ns_emu.topology.edge import Edge
from ns_emu.topology.errors import TopologyError
from ns_emu.topology.host_kind import HostKind
from ns_emu.topology.no_self_links import NoSelfLinks
from ns_emu.topology.no_switch_loops import NoSwitchLoops
from ns_emu.topology.node_kind import NodeKind
from ns_emu.topology.physical_topology import PhysicalTopology
from ns_emu.topology.port import Port
from ns_emu.topology.segment import Segment
from ns_emu.topology.switch_kind import SwitchKind
from ns_emu.topology.topology_rule import TopologyRule
