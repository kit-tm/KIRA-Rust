from __future__ import annotations

import contextlib
import socket
import threading
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any, ClassVar

import varlink

from kira_emu.clients.unix_socket import connect_in_netns

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode


@dataclass(eq=False)
class VarlinkService:
    """
    Access to a varlink service of the node, e.g. of kirad or kira-dht.

    The connection is kept open for all calls and reopened after it failed,
    e.g. after the service restarted. Calls are serialized.
    """

    # the interface and the address (in the namespace of the node) of the service
    INTERFACE: ClassVar[str]
    ADDRESS: ClassVar[str]
    TIMEOUT: ClassVar[float] = 10.0
    # Shared by all nodes: caches the parsed descriptions of the interfaces
    _client: ClassVar[varlink.Client] = varlink.Client()

    node: KIRANode
    _socket: socket.socket | None = field(default=None, init=False, repr=False)
    # Handlers of the interface and `org.varlink.service`, sharing the socket
    _interface: Any = field(default=None, init=False, repr=False)
    _service: Any = field(default=None, init=False, repr=False)
    _lock: threading.Lock = field(
        default_factory=threading.Lock, init=False, repr=False
    )

    def _connect(self, timeout: float) -> socket.socket:
        """The socket connected to the service, opened if there is none."""
        if self._socket is None:
            sock = connect_in_netns(
                self.node, self.ADDRESS.removeprefix("unix:").replace("@", "\0", 1)
            )
            try:
                sock.settimeout(timeout)
                self._interface = self._client.open(self.INTERFACE, connection=sock)
                self._service = self._client.open(
                    "org.varlink.service", connection=sock
                )
            except BaseException:
                sock.close()
                raise
            self._socket = sock
        return self._socket

    def close(self) -> None:
        """Closes the connection to the service.

        The next call reopens it.
        """
        if self._socket is not None:
            with contextlib.suppress(OSError):
                self._socket.shutdown(socket.SHUT_RDWR)
            self._socket.close()
            self._socket = self._interface = self._service = None

    def _call(
        self, method: str, timeout: float, /, *, service: bool = False, **params: Any
    ) -> dict[str, Any]:
        """Calls a method of the interface, or of `org.varlink.service`."""
        with self._lock:  # parallel socket calls to varlink are bad
            reused = self._socket is not None
            while True:
                try:
                    self._connect(timeout).settimeout(timeout)
                    handler = self._service if service else self._interface
                    return getattr(handler, method)(**params)
                except varlink.VarlinkError:
                    # Error reply of the called method
                    # The reply has been read completely: Connection can be reused
                    raise
                except OSError as e:
                    # Close connection as reply may still be in-flight
                    self.close()

                    # Fresh connection failed, only try connecting once
                    if not reused or isinstance(e, TimeoutError):
                        raise

                    # Try reconnecting to failed connection
                    reused = False
                except BaseException:
                    self.close()
                    raise
