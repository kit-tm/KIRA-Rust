from dataclasses import dataclass


@dataclass(frozen=True)
class Frame:
    """An Ethernet frame received on an interface."""

    dst: str
    src: str
    ethertype: int
    payload: bytes

    @property
    def is_multicast(self) -> bool:
        return int(self.dst.split(":")[0], 16) & 1 == 1
