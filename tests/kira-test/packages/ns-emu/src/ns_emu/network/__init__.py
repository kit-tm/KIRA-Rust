"""The emulated network: hosts, switches and the cables between them.

Every switch is a Linux bridge in a namespace of its own. A cable is a veth pair
between two hosts, from a host to a bridge (a switch port) or between two bridges (a
trunk). Cables fail in two ways: `down()` (the carrier is lost) and `hang()` (frames
are dropped, the carrier stays). A segment can also drop the frames between two of
its ports, in one or both directions (`EmulatedSegment.block`).
"""

from ns_emu.network.bridge_filter import BridgeFilter
from ns_emu.network.cable import Cable
from ns_emu.network.capture import capture
from ns_emu.network.emulated_segment import EmulatedSegment
from ns_emu.network.foreign_cable import ForeignCable
from ns_emu.network.frame import Frame
from ns_emu.network.ingress_drop import drop_ingress
from ns_emu.network.network import Network
from ns_emu.network.switch import BRIDGE, Switch
from ns_emu.network.switch_port import SwitchPort
from ns_emu.network.trunk import Trunk
from ns_emu.network.veth_cable import VethCable
from ns_emu.network.vxlan_cable import VxlanCable
