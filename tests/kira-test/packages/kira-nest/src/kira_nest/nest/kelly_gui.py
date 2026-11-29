"""Access to the GUI of kellyd from the host, see the debug shell command `kelly_gui`.

kellyd serves its GUI and REST API inside the network namespace of its node, which a
browser on the host can't reach. `KellyGuiProxy` listens on the host and forwards each
request to kellyd of the selected node: the connection is opened by a thread that
entered the namespace of the node (`setns` changes the namespace of the calling thread
only), and sockets stay in the namespace they were created in.

Besides, the proxy serves what only the emulation knows, for the GUI to show the names
of the nodes and to compare the discovered with the emulated topology:

- `GET /nest/names`: `{"<NodeId>": "<name>", ...}`
- `GET /nest/topology`: the nodes and links of the emulated topology (the links that are
  up) in the connected component of the selected node,
  `{"nodes": ["<NodeId>", ...], "links": [["<NodeId>", "<NodeId>"], ...]}`
"""

from __future__ import annotations

import http.client
import json
import logging
import os
import socket
import threading
from collections.abc import Callable
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import networkx as nx

logger = logging.getLogger(__name__)

KELLY_API_PORT = 8081

# headers of a single connection, not forwarded (RFC 9110, 7.6.1)
HOP_BY_HOP = {
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
}


def netns_path(name: str) -> Path:
    """Path of the named network namespace (as created by `ip netns add`)."""
    return Path("/run/netns") / name


def connect_in_netns(netns: Path, host: str, port: int) -> socket.socket:
    """Opens a TCP connection from inside the network namespace `netns`.

    Enters the namespace with the calling thread only and returns to the namespace of
    the process afterwards, so other threads aren't affected.
    """
    own = os.open("/proc/self/ns/net", os.O_RDONLY)
    target = os.open(netns, os.O_RDONLY)
    try:
        os.setns(target, os.CLONE_NEWNET)
        try:
            return socket.create_connection((host, port), timeout=10)
        finally:
            os.setns(own, os.CLONE_NEWNET)
    finally:
        os.close(target)
        os.close(own)


def component_topology(
    graph: nx.Graph, node_ids: dict[Any, str], start: Any
) -> dict[str, list]:
    """The nodes and links of the connected component of `start` as NodeIds.

    `graph` contains the links that are up, `node_ids` maps the topology ids to NodeIds.
    """
    if start not in graph:
        return {"nodes": [node_ids[start]], "links": []}
    component = nx.node_connected_component(graph, start)
    return {
        "nodes": sorted(node_ids[tid] for tid in component),
        "links": sorted(
            sorted((node_ids[x], node_ids[y]))
            for x, y in graph.subgraph(component).edges()
        ),
    }


class KellyGuiProxy(ThreadingHTTPServer):
    """HTTP server on the host forwarding to kellyd in the namespace of a node.

    `names` returns the names of the nodes by NodeId, `topology` the emulated topology,
    both evaluated per request (links may go down and up meanwhile).
    """

    daemon_threads = True

    def __init__(
        self,
        address: tuple[str, int],
        netns: Path,
        names: Callable[[], dict[str, str]],
        topology: Callable[[], dict[str, list]],
        kelly_port: int = KELLY_API_PORT,
    ) -> None:
        self.netns = netns
        self.names = names
        self.topology = topology
        self.kelly_port = kelly_port
        if ":" in address[0]:
            self.address_family = socket.AF_INET6
        super().__init__(address, _Handler)
        self._thread: threading.Thread | None = None

    def retarget(self, netns: Path, topology: Callable[[], dict[str, list]]) -> None:
        """Forwards to kellyd of another node from now on."""
        self.netns = netns
        self.topology = topology

    def start(self) -> None:
        self._thread = threading.Thread(
            target=self.serve_forever, name="kelly-gui-proxy", daemon=True
        )
        self._thread.start()

    def stop(self) -> None:
        self.shutdown()
        self.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5)

    @property
    def url(self) -> str:
        host, port = self.server_address[:2]
        if ":" in host:
            host = f"[{host}]"
        return f"http://{host}:{port}/"


class _Handler(BaseHTTPRequestHandler):
    server: KellyGuiProxy
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        logger.debug("kelly_gui: " + format, *args)

    def do_GET(self) -> None:
        path = self.path.split("?", 1)[0]
        if path == "/nest/names":
            self._reply_json(self.server.names())
        elif path == "/nest/topology":
            self._reply_json(self.server.topology())
        else:
            self._forward()

    def do_POST(self) -> None:
        self._forward()

    def _reply_json(self, value: object) -> None:
        body = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _reply_error(self, status: int, message: str) -> None:
        body = message.encode()
        self.send_response(status)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _forward(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else None
        try:
            sock = connect_in_netns(self.server.netns, "::1", self.server.kelly_port)
        except OSError as e:
            self._reply_error(502, f"kellyd is not reachable in the node: {e}")
            return
        # a discovery is answered when it is complete, which may take long
        sock.settimeout(None)
        conn = http.client.HTTPConnection("localhost", self.server.kelly_port)
        conn.sock = sock
        try:
            headers = {
                k: v
                for k, v in self.headers.items()
                if k.lower() not in HOP_BY_HOP and k.lower() != "host"
            }
            conn.request(self.command, self.path, body=body, headers=headers)
            response = conn.getresponse()
            data = response.read()
        except (OSError, http.client.HTTPException) as e:
            self._reply_error(502, f"forwarding to kellyd failed: {e}")
            return
        finally:
            conn.close()

        self.send_response(response.status, response.reason)
        for k, v in response.getheaders():
            if k.lower() not in HOP_BY_HOP and k.lower() != "content-length":
                self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
