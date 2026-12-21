"""Scale benchmark of kirad in an emulated topology, also spanning several hosts.

`kirabench run` starts the topology (see `KIRATest`, `--cluster` as with kiratest) and
measures, in this order:

- convergence: the time until random node pairs ping each other (sources are local
  nodes, destinations any node of the topology),
- in a cluster, the time until all hosts have converged (see below),
- a recheck of all pairs, and for the pairs failing it how long they stay down, their
  destination host and the path the forwarding tables give,
- the packet stretch: the underlay hops of random pairs along the forwarding tables of
  the nodes, across hosts as well, divided by the hops of the shortest path,
- optionally the recovery from links failing at once and coming back, and from nodes
  crashing at once (kirad killed, links down) and restarting.

The phases happen at fixed times after a common start (`--start-at`), so that the
hosts of a cluster fail their links and nodes at the same time. Each host fails only
its own part; all hosts pick the same links and nodes from the topology and the seed.

All hosts of a cluster must run kirabench with the same files and arguments. They talk
to each other over HTTP on `--port` of their underlay address: a host serves the time
it converged and the forwarding queries for tracing paths through its nodes. A host
that converged waits until all others have, before it rechecks the pairs; before that,
the network as a whole still changes and the CPUs of the hosts are still saturated.

`kirabench run` prints its progress and writes the results as JSON (`--result`),
including the wall times of the phases. With `KIRA_STATS_DIR` and `STATS_INTERVAL`
(see the kira-test README), `kirabench phases` sums up the control message overhead per
phase from the statistics of the nodes of one or more hosts.
"""

from __future__ import annotations

import argparse
import http.server
import json
import logging
import random
import socket
import subprocess
import sys
import threading
import time
import urllib.request
from collections import defaultdict
from collections.abc import Hashable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import TYPE_CHECKING, Any

import networkx as nx
from kira_common.domain import NodeIP, PathIP

if TYPE_CHECKING:
    from ns_emu.cluster import Cluster

    from kira_emu.emulation.test import KIRATest

logger = logging.getLogger(__name__)

# a pair of a local source, the destination and its NodeIP
Pair = tuple[Hashable, Hashable, str]

PING_THREADS = 32
TRACE_THREADS = 16
RECHECK_RETRY_S = 120.0
RECOVERY_TIMEOUT_S = 300.0

_IP_CLASSES = {"NodeIP": NodeIP, "PathIP": PathIP}


def _enc(ip: NodeIP | PathIP | None) -> dict[str, str] | None:
    return None if ip is None else {"cls": type(ip).__name__, "ip": str(ip)}


def _dec(d: dict[str, str] | None) -> Any:
    return None if d is None else _IP_CLASSES[d["cls"]](d["ip"])


def load1() -> float:
    """The load average of the host over the last minute."""
    return float(Path("/proc/loadavg").read_text().split()[0])


class Peers:
    """The HTTP service of this host for the other hosts of the cluster, and the client
    of theirs.

    GET / answers when this host converged (wall time, null before), POST / answers a
    forwarding query (next_ip, encap_labels, next_hop) of a local node.
    """

    def __init__(self, test: KIRATest, cluster: Cluster, port: int) -> None:
        self.test = test
        self.cluster = cluster
        self.port = port
        self.converged_at: float | None = None
        peers = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args: Any) -> None:
                pass

            def _reply(self, body: object) -> None:
                data = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:  # noqa: N802
                self._reply({"converged_at": peers.converged_at})

            def do_POST(self) -> None:  # noqa: N802
                req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                try:
                    node = peers.test.topology.nodes[req["tid"]]
                    result = peers.query(node, req["op"], _dec(req["ip"]))
                    self._reply({"ok": True, "result": result})
                except Exception as e:  # noqa: BLE001
                    self._reply({"ok": False, "error": repr(e)})

        self.server = http.server.ThreadingHTTPServer(
            (str(cluster.local_host.address), port), Handler
        )
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    @staticmethod
    def query(node: Any, op: str, ip: Any) -> Any:
        if op == "next_ip":
            return _enc(node.forwarding.next_ip(ip))
        if op == "encap_labels":
            labels = node.forwarding.encap_labels(ip)
            return None if labels is None else [_enc(label) for label in labels]
        if op == "next_hop":
            return _enc(node.forwarding.next_hop(ip))
        raise ValueError(op)

    def url(self, host: str) -> str:
        return f"http://{self.cluster.hosts[host].address}:{self.port}/"

    def wait_all_converged(self, deadline: float) -> dict[str, float]:
        """Marks this host as converged and waits until all others are, at most until
        the monotonic time `deadline`. Returns the wall times the hosts converged."""
        self.converged_at = time.time()
        done = {self.cluster.local: self.converged_at}
        while len(done) < len(self.cluster.hosts) and time.monotonic() < deadline:
            for host in self.cluster.hosts:
                if host in done:
                    continue
                try:
                    with urllib.request.urlopen(self.url(host), timeout=10) as r:
                        at = json.loads(r.read())["converged_at"]
                except (OSError, ValueError):
                    at = None
                if at is not None:
                    done[host] = at
            if len(done) < len(self.cluster.hosts):
                time.sleep(2)
        return done

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class RemoteNode:
    """A node of another host, answering the forwarding queries of tracing via Peers."""

    def __init__(self, peers: Peers, host: str, tid: Hashable) -> None:
        self.url = peers.url(host)
        self.tid = tid

    def _call(self, op: str, ip: Any) -> Any:
        data = json.dumps({"tid": self.tid, "op": op, "ip": _enc(ip)}).encode()
        request = urllib.request.Request(self.url, data)
        with urllib.request.urlopen(request, timeout=30) as r:
            rsp = json.loads(r.read())
        if not rsp["ok"]:
            raise RuntimeError(rsp["error"])
        return rsp["result"]

    def next_ip(self, ip: Any) -> Any:
        return _dec(self._call("next_ip", ip))

    def encap_labels(self, ip: Any) -> Any:
        r = self._call("encap_labels", ip)
        return None if r is None else [_dec(x) for x in r]

    def next_hop(self, ip: Any) -> Any:
        return _dec(self._call("next_hop", ip))


class Bench:
    """One run of the benchmark on this host (see the module documentation)."""

    def __init__(
        self,
        test: KIRATest,
        graph: nx.Graph,
        args: argparse.Namespace,
        cluster: Cluster | None,
        t_started: float,
    ) -> None:
        self.test = test
        self.graph = graph
        self.args = args
        self.cluster = cluster
        self.t_started = t_started
        self.t0_wall = args.start_at or time.time()
        self.peers = Peers(test, cluster, args.port) if cluster else None
        topo = test.topology
        self.local = [topo.tid(n) for n in topo.nodes]
        self.local_set = set(self.local)
        self.dests = [(tid, str(cfg.ipv6)) for tid, cfg in topo.configs()]
        self.ip_of = dict(self.dests)
        self.rng = random.Random(args.seed)
        self.pairs = self.random_pairs(args.pairs, self.rng)
        self.phase_wall = {"started": time.time() - (time.monotonic() - t_started)}
        self.result: dict[str, Any] = {
            "nodes": len(graph),
            "local": len(self.local),
            "converged": None,
        }

    def host_of(self, tid: Hashable) -> str | None:
        return self.cluster.host_of(tid) if self.cluster else None

    def random_pairs(self, n: int, rng: random.Random) -> list[Pair]:
        pairs: list[Pair] = []
        while len(pairs) < n:
            x = rng.choice(self.local)
            y, ip = rng.choice(self.dests)
            if x != y:
                pairs.append((x, y, ip))
        return pairs

    def ping(self, pair: Pair) -> bool:
        x, _, ip = pair
        with self.test.topology.nodes[x].entered():
            r = subprocess.run(
                ["ping", "-6", "-c1", "-W1", ip], capture_output=True, check=False
            )
        return r.returncode == 0

    def ping_all(self, pool: ThreadPoolExecutor, pairs: list[Pair]) -> list[Pair]:
        """Pings the pairs once, returns those that failed."""
        ok = list(pool.map(self.ping, pairs))
        return [pr for pr, o in zip(pairs, ok, strict=True) if not o]

    def _handle(self, ip: NodeIP) -> tuple[Any, Hashable]:
        """The local node or a proxy of the remote node with the NodeIP, and its tid."""
        topo = self.test.topology
        tid = topo.tid_of(ip)
        node = topo.nodes.get(tid)
        if node is not None:
            return node, tid
        assert self.peers is not None
        return RemoteNode(self.peers, self.cluster.host_of(tid), tid), tid

    def trace_hops(self, src: Hashable, dst_ip: str, maxhops: int = 200) -> int | None:  # noqa: PLR0911
        """The underlay hops of a packet from the local node `src` to `dst_ip` along the
        forwarding tables, as `KIRATest.traceroute` follows them, but through the nodes
        of other hosts as well. None if the packet doesn't arrive."""
        cur = self.test.topology.nodes[src]
        cur_tid, cur_ip = src, cur.node_id.to_node_ip()
        stack: list[Any] = [NodeIP(dst_ip)]
        hops = 0
        for _ in range(4 * maxhops):
            while True:
                top = stack[-1]
                if isinstance(top, PathIP):
                    nip = cur.forwarding.next_ip(top)
                    if nip is None:
                        return None
                    if nip == cur_ip:
                        stack.pop()
                        continue
                    stack[-1] = nip
                    break
                if top == cur_ip:
                    return hops if len(stack) == 1 else None
                labels = cur.forwarding.encap_labels(top)
                if labels is None:
                    return None
                stack.extend(reversed(labels))
                break
            nip = cur.forwarding.next_hop(stack[-1])
            if nip is None:
                return None
            nxt, nxt_tid = self._handle(nip)
            if nxt_tid != cur_tid:
                hops += 1
                if hops > maxhops:
                    return None
            cur, cur_tid, cur_ip = nxt, nxt_tid, nip
        return None

    def try_trace(self, src: Hashable, dst_ip: str) -> int | None:
        try:
            return self.trace_hops(src, dst_ip)
        except Exception:
            logger.exception("tracing %s -> %s failed", src, dst_ip)
            return None

    def log(self, msg: str) -> None:
        print(msg, flush=True)

    def wait_until(self, offset: float) -> None:
        """Waits until `offset` seconds after the common start."""
        d = self.t0_wall + offset - time.time()
        if d < 0:
            self.log(f"WARNING: phase at {offset}s is {-d:.0f}s late")
        else:
            time.sleep(d)

    # ---- the phases ----

    def converge(self) -> bool:
        pending = self.pairs
        with ThreadPoolExecutor(PING_THREADS) as pool:
            while True:
                pending = self.ping_all(pool, pending)
                el = time.monotonic() - self.t_started
                self.log(
                    f"t={el:5.0f}s failed {len(pending):3}/{len(self.pairs)} "
                    f"load {load1():.0f}"
                )
                if not pending:
                    self.result["converged"] = round(el)
                    return True
                if el > self.args.timeout:
                    return False
                time.sleep(5)

    def wait_for_hosts(self) -> None:
        if self.peers is None:
            return
        local_at = time.time()
        done = self.peers.wait_all_converged(self.t_started + self.args.timeout)
        started = self.phase_wall["started"]
        self.result["hosts_converged"] = {
            h: round(t - started) for h, t in done.items()
        }
        complete = len(done) == len(self.cluster.hosts)
        self.result["all_converged"] = (
            round(time.monotonic() - self.t_started) if complete else None
        )
        self.phase_wall["all_converged"] = time.time()
        self.log(
            f"hosts converged: {len(done)} of {len(self.cluster.hosts)}, waited "
            f"{time.time() - local_at:.0f}s, load {load1():.0f}"
        )

    def recheck(self) -> None:
        with ThreadPoolExecutor(PING_THREADS) as pool:
            failed = self.ping_all(pool, self.pairs)
            self.result["recheck_failed"] = len(failed)
            self.log(f"recheck: {len(failed)} of {len(self.pairs)} failed")
            # retry first: tracing takes seconds per pair while the CPUs are saturated
            t = time.monotonic()
            recovered: dict[Pair, float] = {}
            pending = failed
            while pending and time.monotonic() - t < RECHECK_RETRY_S:
                time.sleep(2)
                still = self.ping_all(pool, pending)
                for pr in set(pending) - set(still):
                    recovered[pr] = round(time.monotonic() - t, 1)
                pending = still
        detail = []
        for pr in failed:
            x, y, ip = pr
            r = {
                "src": x,
                "dst": y,
                "dst_host": self.host_of(y),
                "shortest": nx.shortest_path_length(self.graph, x, y),
                "trace_hops": self.try_trace(x, ip),
                "recovered_after_s": recovered.get(pr),
            }
            detail.append(r)
            self.log(
                f"  RECHECKFAIL {x}>{y} dst_host={r['dst_host']} "
                f"shortest={r['shortest']} "
                f"trace_hops={r['trace_hops']} recovered_after={r['recovered_after_s']}"
            )
        if failed:
            self.log(
                f"recheck retry: {len(recovered)} of {len(failed)} recovered within "
                f"{RECHECK_RETRY_S:.0f}s"
            )
        self.result["recheck_detail"] = detail
        self.phase_wall["converged"] = time.time()

    def stretch(self) -> None:
        pairs = self.random_pairs(
            self.args.trace_pairs, random.Random(self.args.seed + 3)
        )
        t = time.monotonic()

        def one(pr: Pair) -> dict[str, Any]:
            x, y, ip = pr
            return {
                "src": x,
                "dst": y,
                "hops": self.try_trace(x, ip),
                "shortest": nx.shortest_path_length(self.graph, x, y),
                "cross_host": self.host_of(x) != self.host_of(y),
            }

        with ThreadPoolExecutor(TRACE_THREADS) as pool:
            traces = list(pool.map(one, pairs))
        if self.args.stretch:
            self.args.stretch.write_text(json.dumps(traces))
        ok = [r for r in traces if r["hops"] is not None]
        st = sorted(r["hops"] / r["shortest"] for r in ok)
        if st:
            self.result["stretch_mean"] = round(sum(st) / len(st), 3)
            self.result["stretch_median"] = round(st[len(st) // 2], 3)
            self.result["stretch_p95"] = round(st[int(0.95 * (len(st) - 1))], 3)
            optimal = sum(1 for r in ok if r["hops"] == r["shortest"])
            self.result["stretch_optimal_share"] = round(optimal / len(ok), 3)
        self.result["traced"] = len(ok)
        self.result["trace_failed"] = len(traces) - len(ok)
        self.log(
            f"traced {len(ok)}/{len(traces)} pairs in {time.monotonic() - t:.0f}s: "
            f"stretch mean {self.result.get('stretch_mean')} median "
            f"{self.result.get('stretch_median')} p95 {self.result.get('stretch_p95')} "
            f"optimal {self.result.get('stretch_optimal_share')}"
        )

    def until_all_ok(
        self, pool: ThreadPoolExecutor, check: list[Pair], label: str
    ) -> float | None:
        """Pings the pairs every second until all answer. Returns the seconds until the
        last one recovered, None if some didn't within RECOVERY_TIMEOUT_S."""
        t = time.monotonic()
        pending = check
        first_fail: dict[Pair, float] = {}
        recovered: dict[Pair, float] = {}
        while True:
            still = self.ping_all(pool, pending)
            el = round(time.monotonic() - t, 1)
            for pr in still:
                first_fail.setdefault(pr, el)
            for pr in set(pending) - set(still):
                if pr in first_fail:
                    recovered[pr] = el
            pending = still
            self.log(
                f"{label} +{el:5.1f}s failed {len(pending):3}/{len(check)} "
                f"load {load1():.0f}"
            )
            if not pending or el > RECOVERY_TIMEOUT_S:
                break
            time.sleep(1)
        self.log(f"  {label}: {len(first_fail)} pairs failed at least once")
        for pr in sorted(first_fail, key=lambda p: recovered.get(p, 1e9)):
            self.log(
                f"  {label} FAILPAIR {pr[0]}>{pr[1]} "
                f"recovered_at={recovered.get(pr, 'never')}"
            )
        return el if not pending else None

    def failure_links(self) -> list[tuple[Hashable, Hashable]]:
        """The same links on all hosts: both ends on one host, the topology stays
        connected."""
        cand = sorted(
            (min(u, v, key=str), max(u, v, key=str))
            for u, v in self.graph.edges()
            if self.host_of(u) == self.host_of(v)
        )
        random.Random(self.args.seed + 1).shuffle(cand)
        g = nx.Graph(self.graph)
        chosen = []
        for u, v in cand:
            if len(chosen) == self.args.fail_links:
                break
            g.remove_edge(u, v)
            if nx.is_connected(g):
                chosen.append((u, v))
            else:
                g.add_edge(u, v)
        return chosen

    def failure_nodes(self) -> list[Hashable]:
        """The same nodes on all hosts: pairwise not adjacent, the rest stays
        connected."""
        nodes = sorted(self.graph.nodes(), key=str)
        random.Random(self.args.seed + 2).shuffle(nodes)
        g = nx.Graph(self.graph)
        chosen: list[Hashable] = []
        for n in nodes:
            if len(chosen) == self.args.fail_nodes:
                break
            if any(m in chosen for m in self.graph.neighbors(n)):
                continue
            g2 = g.copy()
            g2.remove_node(n)
            if nx.is_connected(g2):
                g = g2
                chosen.append(n)
        return chosen

    def fail_links(self) -> None:
        topo = self.test.topology
        failed = self.failure_links()
        mine = [(u, v) for u, v in failed if u in self.local_set]
        # across each failed link in both directions, and the random pairs
        check = [(u, v, self.ip_of[v]) for u, v in mine]
        check += [(v, u, self.ip_of[u]) for u, v in mine]
        check += self.pairs
        self.log(f"failing {len(mine)} local of {len(failed)} links: {mine}")
        with ThreadPoolExecutor(PING_THREADS) as pool:
            self.wait_until(self.args.fail_at)
            self.phase_wall["links_failed"] = time.time()
            for u, v in mine:
                topo.links[u, v].down()
            self.result["fail_recovered"] = self.until_all_ok(
                pool, check, "after failure"
            )
            self.wait_until(self.args.restore_at)
            self.phase_wall["links_restored"] = time.time()
            for u, v in mine:
                topo.links[u, v].up()
            self.result["restore_ok"] = self.until_all_ok(pool, check, "after restore")

    def node_checks(self, failed: list[Hashable]) -> tuple[list[Pair], list[Pair]]:
        """The pairs to check while the nodes are down, and those after they
        restarted."""
        fset = set(failed)
        # the neighbors of each crashed node ping each other
        during = [
            (x, y, self.ip_of[y])
            for n in failed
            for x in self.graph.neighbors(n)
            if x in self.local_set
            for y in self.graph.neighbors(n)
            if y != x
        ]
        during += [pr for pr in self.pairs if pr[0] not in fset and pr[1] not in fset]
        # restarted nodes ping random others, others ping each crashed node
        after = []
        for n in failed:
            if n not in self.local_set:
                continue
            for _ in range(10):
                y, ip = self.rng.choice(self.dests)
                if y != n and y not in fset:
                    after.append((n, y, ip))
        others = [x for x in self.local if x not in fset]
        if others:
            after += [
                (self.rng.choice(others), n, self.ip_of[n])
                for n in failed
                for _ in range(5)
            ]
        return during, during + after

    def fail_nodes(self) -> None:
        topo = self.test.topology
        failed = self.failure_nodes()
        mine = [n for n in failed if n in self.local_set]
        during, after = self.node_checks(failed)
        self.log(f"crashing {len(mine)} local of {len(failed)} nodes: {mine}")
        with ThreadPoolExecutor(PING_THREADS) as pool:
            self.wait_until(self.args.node_fail_at)
            self.phase_wall["nodes_crashed"] = time.time()
            for n in mine:
                self.test.stop_daemon(topo.nodes[n], kill=True)
                for _, link in topo.links[n, ...]:
                    link.down()
            self.result["node_fail_recovered"] = self.until_all_ok(
                pool, during, "after crash"
            )
            self.wait_until(self.args.node_restore_at)
            self.phase_wall["nodes_restarted"] = time.time()
            for n in mine:
                for _, link in topo.links[n, ...]:
                    link.up()
                if not self.test.start_daemon(topo.nodes[n]):
                    self.log(f"WARNING: kirad of {n} not up after the restart")
            self.result["node_restart_ok"] = self.until_all_ok(
                pool, after, "after restart"
            )

    def run(self) -> bool:
        if not self.converge():
            return False
        self.wait_for_hosts()
        self.recheck()
        if self.args.trace_pairs:
            self.stretch()
        if self.args.fail_links:
            self.fail_links()
        if self.args.fail_nodes:
            self.fail_nodes()
        if self.args.hold:
            self.log(f"holding {self.args.hold}s")
            time.sleep(self.args.hold)
        return True

    def finish(self) -> None:
        self.phase_wall["end"] = time.time()
        self.result["phase_wall"] = self.phase_wall
        self.result["t0_wall"] = self.t0_wall
        self.log(json.dumps(self.result))
        if self.args.result:
            self.args.result.write_text(json.dumps(self.result))
        if self.peers is not None:
            self.peers.close()


# ---- control message overhead per phase ----

# a phase and the key of its start in phase_wall; it ends where the next one starts
PHASES = [
    ("convergence", "started"),
    ("steady", "converged"),
    ("links failed", "links_failed"),
    ("links restored", "links_restored"),
    ("nodes crashed", "nodes_crashed"),
    ("nodes restarted", "nodes_restarted"),
]


class Overhead:
    """Messages and bytes kirad sent per phase, from the statistics of the nodes."""

    def __init__(self) -> None:
        self.msgs: dict[str, float] = defaultdict(float)
        self.wire: dict[str, float] = defaultdict(float)
        self.node_s: dict[str, float] = defaultdict(float)
        self.kinds: dict[str, dict[str, float]] = defaultdict(
            lambda: defaultdict(float)
        )
        self.lengths: dict[str, list[float]] = defaultdict(list)

    def add_run(self, result: Path, stats: Path) -> None:
        pw = json.loads(result.read_text())["phase_wall"]
        starts = [(name, pw[key]) for name, key in PHASES if key in pw]
        ends = [t for _, t in starts[1:]] + [pw["end"]]
        bounds = [(name, a, b) for (name, a), b in zip(starts, ends, strict=True)]
        for name, a, b in bounds:
            self.lengths[name].append(b - a)
        for f in stats.glob("*.jsonl"):
            self._add_node(f, bounds)

    def _add_node(self, f: Path, bounds: list[tuple[str, float, float]]) -> None:
        prev = None
        for line in f.read_text().splitlines():
            try:
                s = json.loads(line)
            except ValueError:
                continue
            t = s["unix_time_s"]
            cur = {
                k: (v["tx_msgs"], v["tx_wire_bytes"]) for k, v in s["per_kind"].items()
            }
            if prev is not None:
                pt, pcur = prev
                # a restarted kirad counts from zero again
                if sum(m for m, _ in cur.values()) < sum(m for m, _ in pcur.values()):
                    pcur = {}
                for name, a, b in bounds:
                    if a < t <= b:
                        self.node_s[name] += t - pt
                        for k, (m, w) in cur.items():
                            pm, pw = pcur.get(k, (0, 0))
                            self.msgs[name] += m - pm
                            self.wire[name] += w - pw
                            self.kinds[name][k] += w - pw
                        break
            prev = (t, cur)

    def report(self) -> str:
        lines = [
            f"{'phase':<16} {'length s':>9} {'msgs/node/s':>12} {'bytes/node/s':>13}"
            "  top kinds by bytes"
        ]
        for name, _ in PHASES:
            ns = self.node_s.get(name)
            if not ns:
                continue
            top = sorted(self.kinds[name].items(), key=lambda kv: -kv[1])[:4]
            tops = ", ".join(f"{k} {v / ns:.0f}" for k, v in top)
            length = sum(self.lengths[name]) / len(self.lengths[name])
            lines.append(
                f"{name:<16} {length:>9.0f} {self.msgs[name] / ns:>12.1f} "
                f"{self.wire[name] / ns:>13.0f}  {tops}"
            )
        lines.append(
            "(sent by kirad per node and second, "
            "bytes on the wire incl. IPv6/UDP headers)"
        )
        return "\n".join(lines)


# ---- command line ----


def _run(args: argparse.Namespace) -> int:
    from kira_emu.emulation.test import KIRATest  # noqa: PLC0415

    graph = nx.readwrite.read_gml(args.gml)
    cluster = None
    if args.cluster:
        from ns_emu.cluster import Cluster  # noqa: PLC0415

        cluster = Cluster.load(args.cluster, args.host or socket.gethostname())
    # NodeIDs missing in the GML file are drawn from it: the same on all hosts
    random.seed(args.seed)
    t0 = time.monotonic()
    test = KIRATest[str](
        graph,
        kirad_binary=args.kirad,
        cluster=cluster,
        start_interval=args.start_interval,
        start_batch=args.start_batch,
    )
    t_started = time.monotonic()
    print(f"setup+start took {t_started - t0:.0f}s", flush=True)
    bench = None
    ok = False
    try:
        bench = Bench(test, graph, args, cluster, t_started)
        ok = bench.run()
    finally:
        if bench is not None:
            bench.finish()
        test.close()
    return 0 if ok else 1


def _phases(args: argparse.Namespace) -> int:
    overhead = Overhead()
    for run in args.rundirs:
        overhead.add_run(run / "result.json", run / "stats")
    print(overhead.report())
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="kirabench",
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    sub = parser.add_subparsers(dest="command", required=True)

    run = sub.add_parser("run", help="run the benchmark on this host (as root)")
    run.add_argument("gml", type=Path, help="topology (the same on all hosts)")
    run.add_argument("kirad", type=Path, help="kirad binary")
    run.add_argument(
        "--cluster", type=Path, help="cluster file (see kiratest --cluster)"
    )
    run.add_argument(
        "--host", help="name of this host in the cluster file (default: hostname)"
    )
    run.add_argument(
        "--port", type=int, default=8199, help="TCP port of the hosts' HTTP service"
    )
    run.add_argument("--seed", type=int, default=1, help="the same on all hosts")
    run.add_argument("--timeout", type=float, default=900, help="seconds to converge")
    run.add_argument("--pairs", type=int, default=300, help="random pairs to ping")
    run.add_argument("--start-interval", type=float, help="see KIRATest")
    run.add_argument("--start-batch", type=int, help="see KIRATest")
    run.add_argument(
        "--start-at",
        type=float,
        help="common start (unix time) of the hosts, origin of the phases",
    )
    run.add_argument(
        "--trace-pairs", type=int, default=0, help="random pairs for the stretch"
    )
    run.add_argument("--fail-links", type=int, default=0, help="links to fail at once")
    run.add_argument(
        "--fail-at", type=float, default=600, help="seconds after the start"
    )
    run.add_argument(
        "--restore-at", type=float, default=900, help="seconds after the start"
    )
    run.add_argument("--fail-nodes", type=int, default=0, help="nodes to crash at once")
    run.add_argument(
        "--node-fail-at", type=float, default=1080, help="seconds after the start"
    )
    run.add_argument(
        "--node-restore-at", type=float, default=1380, help="seconds after the start"
    )
    run.add_argument(
        "--hold", type=float, default=0, help="seconds to keep running at the end"
    )
    run.add_argument("--result", type=Path, help="write the results as JSON")
    run.add_argument("--stretch", type=Path, help="write the traced pairs as JSON")
    run.set_defaults(func=_run)

    phases = sub.add_parser("phases", help="control message overhead per phase")
    phases.add_argument(
        "rundirs",
        type=Path,
        nargs="+",
        help="directories with result.json and stats/ (one per host)",
    )
    phases.set_defaults(func=_phases)

    args = parser.parse_args(argv)
    logging.basicConfig(level=logging.WARNING)
    return args.func(args)


def run_bench() -> None:
    sys.exit(main())
