"""The default parts a network is built from: builders, cable factories and steps."""

from ns_emu.network.builders import HostBuilder, NodeBuilder, SwitchBuilder
from ns_emu.network.factories import (
    CableFactory,
    SwitchPortFactory,
    TrunkFactory,
    VethCableFactory,
)
from ns_emu.network.setup import (
    AttachPorts,
    BringUp,
    BuildCables,
    BuildDevices,
    BuildSegments,
    ConnectVeths,
    CreateBridges,
    CreateNamespaces,
    SetupStep,
    WaitIpv6Ready,
)


def default_builders() -> list[NodeBuilder]:
    return [HostBuilder(), SwitchBuilder()]


def default_factories() -> list[CableFactory]:
    return [VethCableFactory(), SwitchPortFactory(), TrunkFactory()]


def default_steps() -> list[SetupStep]:
    """Building the objects first, then the system calls, each batched over the
    whole network.
    """
    return [
        BuildDevices(),
        BuildSegments(),
        BuildCables(),
        CreateNamespaces(),
        CreateBridges(),
        ConnectVeths(),
        AttachPorts(),
        BringUp(),
        WaitIpv6Ready(),
    ]


def insert_after(
    steps: list[SetupStep], step_type: type[SetupStep], *new: SetupStep
) -> list[SetupStep]:
    """The steps with `new` right after the first step of `step_type`."""
    index = next(i for i, step in enumerate(steps) if isinstance(step, step_type))
    return [*steps[: index + 1], *new, *steps[index + 1 :]]
