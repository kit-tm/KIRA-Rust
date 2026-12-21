from __future__ import annotations

import socket

from ns_emu.netns import Namespace


def connect_in_netns(ns: Namespace, address: str) -> socket.socket:
    """Connects to the unix socket `address` in the network namespace.

    Abstract sockets are scoped per network namespace, so the socket is created
    while the calling thread entered it: The socket stays in it.
    """
    with ns.entered():
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(address)
        except BaseException:
            sock.close()
            raise
    return sock
