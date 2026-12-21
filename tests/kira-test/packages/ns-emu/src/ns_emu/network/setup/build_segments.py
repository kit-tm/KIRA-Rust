from __future__ import annotations

from typing import TYPE_CHECKING

from ns_emu.network.emulated_segment import EmulatedSegment
from ns_emu.network.setup.setup_step import SetupStep

if TYPE_CHECKING:
    from ns_emu.network.network import Network


class BuildSegments(SetupStep):
    """Groups the switches by segment."""

    def run(self, network: Network) -> None:
        for segment in network.topology.segments:
            emulated = EmulatedSegment(segment)
            for tid in segment.switches:
                emulated.switches[tid] = network.switches[tid]
            network.segments[segment.name] = emulated
