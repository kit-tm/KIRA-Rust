"""Capturing the frames that arrive at an interface, without tcpdump."""

import select
import socket
import time

from ns_emu.netns import Namespace
from ns_emu.network.frame import Frame

_ETH_P_ALL = 0x0003


def _mac(raw: bytes) -> str:
    return ":".join(f"{b:02x}" for b in raw)


def capture(ns: Namespace, ifname: str, duration: float) -> list[Frame]:
    """The frames arriving at the interface in the namespace for `duration` seconds.

    With a packet socket, so it needs no tcpdump; outgoing frames are left out.
    """
    with ns.entered():
        sock = socket.socket(
            socket.AF_PACKET, socket.SOCK_RAW, socket.htons(_ETH_P_ALL)
        )
    frames = []
    try:
        sock.bind((ifname, 0))
        deadline = time.monotonic() + duration
        while (left := deadline - time.monotonic()) > 0:
            ready, _, _ = select.select([sock], [], [], left)
            if not ready:
                continue
            data, address = sock.recvfrom(65535)
            if address[2] == socket.PACKET_OUTGOING:
                continue
            frames.append(
                Frame(
                    _mac(data[0:6]),
                    _mac(data[6:12]),
                    int.from_bytes(data[12:14]),
                    data[14:],
                )
            )
    finally:
        sock.close()
    return frames
