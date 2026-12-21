"""The steps that set up a network, in order (see `default_steps`).

Each step is a class of its own; a feature that needs more setup adds a step
(`insert_after`) instead of changing the network.
"""

from ns_emu.network.setup.attach_ports import AttachPorts
from ns_emu.network.setup.bring_up import BringUp
from ns_emu.network.setup.build_cables import BuildCables
from ns_emu.network.setup.build_devices import BuildDevices
from ns_emu.network.setup.build_segments import BuildSegments
from ns_emu.network.setup.connect_veths import ConnectVeths
from ns_emu.network.setup.create_bridges import CreateBridges
from ns_emu.network.setup.create_namespaces import CreateNamespaces
from ns_emu.network.setup.set_sysctls import SetSysctls
from ns_emu.network.setup.setup_step import SetupStep
from ns_emu.network.setup.wait_ipv6_ready import WaitIpv6Ready
