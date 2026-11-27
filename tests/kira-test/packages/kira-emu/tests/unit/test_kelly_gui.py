"""The proxy serving the GUI of kellyd on the host (kira_emu.emulation.kelly_gui)."""

import json
import socket
import threading
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import networkx as nx
import pytest
from kira_emu.emulation import kelly_gui
from kira_emu.emulation.kelly_gui import KellyGuiProxy, component_topology


def test_component_topology_is_limited_to_the_component():
    graph = nx.Graph([(1, 2), (2, 3), (4, 5)])
    ids = {1: "a1", 2: "b2", 3: "c3", 4: "d4", 5: "e5"}
    assert component_topology(graph, ids, 3) == {
        "nodes": ["a1", "b2", "c3"],
        "links": [["a1", "b2"], ["b2", "c3"]],
    }


def test_component_topology_of_isolated_node():
    graph = nx.Graph([(1, 2)])
    graph.add_node(3)
    ids = {1: "a1", 2: "b2", 3: "c3"}
    assert component_topology(graph, ids, 3) == {"nodes": ["c3"], "links": []}
    # a node without links up isn't part of the restricted view at all
    assert component_topology(nx.Graph(), ids, 3) == {"nodes": ["c3"], "links": []}


class _FakeKellyd(BaseHTTPRequestHandler):
    """Answers like kellyd: GET returns the path, POST the body."""

    def log_message(self, *_args: object) -> None:
        pass

    def _reply(self, status: int, body: bytes, content_type: str) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        if self.path.startswith("/kelly/topology"):
            self._reply(404, b"no topology discovered yet", "text/plain")
        else:
            self._reply(
                200, json.dumps({"path": self.path}).encode(), "application/json"
            )

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length)
        self._reply(
            200,
            json.dumps({"post": self.path, "body": body.decode()}).encode(),
            "application/json",
        )


@pytest.fixture
def proxy(monkeypatch):
    kellyd = ThreadingHTTPServer(("127.0.0.1", 0), _FakeKellyd)
    threading.Thread(target=kellyd.serve_forever, daemon=True).start()
    port = kellyd.server_address[1]
    netns_seen = []

    # entering a namespace needs privileges: connect to the fake kellyd instead
    def connect(netns: Path, _host: str, _port: int) -> socket.socket:
        netns_seen.append(netns)
        return socket.create_connection(("127.0.0.1", port))

    monkeypatch.setattr(kelly_gui, "connect_in_netns", connect)
    server = KellyGuiProxy(
        ("127.0.0.1", 0),
        Path("/run/netns/node-1"),
        lambda: {"a1": "n1"},
        lambda: {"nodes": ["a1"], "links": []},
        kelly_port=port,
    )
    server.start()
    yield server, netns_seen
    server.stop()
    kellyd.shutdown()
    kellyd.server_close()


def _get(url: str, data: bytes | None = None) -> tuple[int, bytes]:
    try:
        with urllib.request.urlopen(url, data=data, timeout=10) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def test_names_and_topology_are_served_by_the_proxy(proxy):
    server, netns_seen = proxy
    assert _get(server.url + "nest/names") == (200, b'{"a1": "n1"}')
    status, body = _get(server.url + "nest/topology")
    assert status == 200
    assert json.loads(body) == {"nodes": ["a1"], "links": []}
    assert netns_seen == []


def test_requests_are_forwarded_to_kellyd_of_the_node(proxy):
    server, netns_seen = proxy
    status, body = _get(server.url + "kelly/stats?x=1")
    assert status == 200
    assert json.loads(body) == {"path": "/kelly/stats?x=1"}

    status, body = _get(server.url + "kelly/discover?completion=3", data=b"")
    assert status == 200
    assert json.loads(body) == {"post": "/kelly/discover?completion=3", "body": ""}

    # errors of kellyd are passed on
    assert _get(server.url + "kelly/topology") == (404, b"no topology discovered yet")
    assert netns_seen == [Path("/run/netns/node-1")] * 3


def test_retarget_switches_the_node(proxy):
    server, netns_seen = proxy
    server.retarget(Path("/run/netns/node-2"), lambda: {"nodes": ["b2"], "links": []})
    _get(server.url + "kelly/stats")
    assert netns_seen == [Path("/run/netns/node-2")]
    assert json.loads(_get(server.url + "nest/topology")[1])["nodes"] == ["b2"]


def test_unreachable_kellyd_is_a_bad_gateway(proxy, monkeypatch):
    server, _ = proxy

    def refuse(*_args: object) -> socket.socket:
        raise ConnectionRefusedError("refused")

    monkeypatch.setattr(kelly_gui, "connect_in_netns", refuse)
    status, body = _get(server.url + "kelly/stats")
    assert status == 502
    assert b"not reachable" in body
