import json
import socket
import threading
import time
from types import SimpleNamespace

import pytest
from kira_emu.emulation.bench import Overhead, Peers


def _cluster(local, port_hosts):
    hosts = {name: SimpleNamespace(address=addr) for name, addr in port_hosts.items()}
    return SimpleNamespace(local=local, hosts=hosts, local_host=hosts[local])


@pytest.fixture
def two_peers(unused_tcp_port):
    addrs = {"a": "127.0.0.1", "b": "127.0.0.2"}
    peers = [Peers(None, _cluster(h, addrs), unused_tcp_port) for h in addrs]
    yield peers
    for p in peers:
        p.close()


@pytest.fixture
def unused_tcp_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def test_a_host_waits_until_all_hosts_converged(two_peers):
    a, b = two_peers
    done = {}
    waiter = threading.Thread(
        target=lambda: done.update(a.wait_all_converged(time.monotonic() + 30))
    )
    waiter.start()
    time.sleep(3)
    assert waiter.is_alive(), "a must wait while b hasn't converged"
    b_done = b.wait_all_converged(time.monotonic() + 30)
    waiter.join(10)
    assert not waiter.is_alive()
    assert set(done) == set(b_done) == {"a", "b"}
    assert done["b"] >= done["a"]


def test_waiting_ends_at_the_deadline_without_the_other_hosts(two_peers):
    a, _ = two_peers
    t = time.monotonic()
    done = a.wait_all_converged(time.monotonic() + 3)
    assert set(done) == {"a"}
    assert time.monotonic() - t < 10


def _snapshot(t, msgs, wire):
    return json.dumps(
        {
            "unix_time_s": t,
            "per_kind": {"ProbeReq": {"tx_msgs": msgs, "tx_wire_bytes": wire}},
        }
    )


def test_overhead_per_phase_counts_restarted_nodes_from_zero(tmp_path):
    stats = tmp_path / "stats"
    stats.mkdir()
    # converging until 10, steady until 20, nodes crashed until the end; the node
    # restarted between 20 and 25
    (tmp_path / "result.json").write_text(
        json.dumps(
            {
                "phase_wall": {
                    "started": 0,
                    "converged": 10,
                    "nodes_crashed": 20,
                    "end": 30,
                }
            }
        )
    )
    (stats / "01.json.jsonl").write_text(
        "\n".join(
            [
                _snapshot(0, 0, 0),
                _snapshot(10, 100, 1000),  # convergence: 10 msgs/s
                _snapshot(15, 120, 1200),
                _snapshot(20, 140, 1400),  # steady: 4 msgs/s
                _snapshot(25, 10, 100),  # restarted: counts from zero again
                _snapshot(30, 20, 200),  # crashed phase: 20 msgs in 10 s
            ]
        )
    )
    overhead = Overhead()
    overhead.add_run(tmp_path / "result.json", stats)
    assert overhead.msgs["convergence"] / overhead.node_s["convergence"] == 10
    assert overhead.msgs["steady"] / overhead.node_s["steady"] == 4
    assert overhead.msgs["nodes crashed"] / overhead.node_s["nodes crashed"] == 2
    report = overhead.report()
    assert "convergence" in report
    assert "ProbeReq" in report
