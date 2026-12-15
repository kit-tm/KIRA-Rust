import logging
import os
import random
import shutil
import subprocess
import time
from collections.abc import Callable
from pathlib import Path
from typing import ClassVar

import pytest
from kira_common.paths import REPO_ROOT
from kira_emu import requirements
from kira_emu.emulation.node import KIRANode
from kira_emu.emulation.test import KIRATest

logger = logging.getLogger(__name__)

# Sweeps check all node pairs of small topologies and random samples of larger ones, so
# that the tests of all topologies take reasonable time.
# Pings: all pairs of topologies up to about 20 nodes.
PING_SWEEP_MAX_PAIRS = 500
# Traceroutes query the forwarding state of every hop, so they are sampled earlier.
TRACEROUTE_SWEEP_MAX_PAIRS = 200

TOPOS_DIR = REPO_ROOT / "tests" / "topos"
assert TOPOS_DIR.exists(), "kira-test topos not found"

TOPOS = os.environ.get("KIRA_TOPOS")
# the topologies of tests/topos the generic tests run on unless KIRA_TOPOS names others
DEFAULT_TOPOS = ["tiny.gml", "triangle.gml", "minimal.gml", "large-100.gml"]


def built_kirad_binary(
    tmp_path_factory: pytest.TempPathFactory, id: str, features: list[str] | None = None
) -> Path:
    """
    Ensure we have the daemon with the given features built.
    """
    return built_binary(tmp_path_factory, "kirad", "KIRAD_BIN", id, features)


def built_binary(
    tmp_path_factory: pytest.TempPathFactory,
    binary: str,
    env_var: str,
    id: str = "",
    features: list[str] | None = None,
) -> Path:
    """
    Ensure we have the binary with the given features built.

    Prefer prebuilt artifact via <env_var>_<id_suffix>. Otherwise build with cargo.
    """

    id_suffix = f"_{id}" if id else ""  # append _ to suffix if set
    env_var = f"{env_var}{id_suffix.upper()}"
    bin = os.environ.get(env_var)
    if bin is not None:
        bin = Path(bin)
        if bin.exists():
            return bin
        else:
            logger.warning(
                f"{env_var}='{bin}' doesn't exist. Fallback: Building binary."
            )

    # Fallback: build the binary (debug)
    target_bin = REPO_ROOT / "target" / "debug" / binary
    tmp_bin_dir = tmp_path_factory.mktemp("bin")

    # copy preexisting debug binary to restore it later on
    if target_bin.exists():
        orig_kirad_dest = tmp_bin_dir / f"{binary}.orig"
        shutil.copy2(target_bin, orig_kirad_dest)
        # don't remove binary to avoid builds
    else:
        orig_kirad_dest = None

    # build binary even if it exists to avoid outdated binary
    feature_args = ["--features", ",".join(features)] if features else []
    env = os.environ.copy()
    subprocess.run(
        ["cargo", "build", "--locked", "--bin", binary] + feature_args,
        cwd=REPO_ROOT,
        check=True,  # propagate failure
        # preexec_fn=_drop_caps,
        env=env,
    )
    assert target_bin.exists(), f"{binary} not built"

    # copy file to temporary destination to avoid overwrites by successive cargo builds
    built_binary_dest = tmp_bin_dir / f"{binary}{id_suffix}"
    shutil.copy2(target_bin, built_binary_dest)

    # Restore preexisting debug binary
    if orig_kirad_dest is not None:
        shutil.copy2(orig_kirad_dest, target_bin)

    return built_binary_dest


def _topo_files():
    if TOPOS is not None:
        return [Path(file_str).resolve() for file_str in TOPOS.split(os.pathsep)]

    return [TOPOS_DIR.resolve() / name for name in DEFAULT_TOPOS]


@pytest.fixture(scope="session")
def topos_dir():
    return TOPOS_DIR


@pytest.fixture(scope="session")
def kirad(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return built_kirad_binary(tmp_path_factory, "")


@pytest.fixture(scope="session")
def kirad_small_k(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return built_kirad_binary(tmp_path_factory, "small-k", ["small_buckets"])


@pytest.fixture(scope="session")
def kira_dht(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return built_binary(tmp_path_factory, "kira-dht", "KIRA_DHT_BIN")


@pytest.fixture(scope="session")
def kira_dns(tmp_path_factory: pytest.TempPathFactory) -> Path:
    return built_binary(tmp_path_factory, "kira-dns", "KIRA_DNS_BIN")


@pytest.fixture(scope="session")
def kellyd(tmp_path_factory: pytest.TempPathFactory) -> Path:
    """The KeLLy daemon, prebuilt via KELLYD_BIN or built with cargo."""
    binary = os.environ.get("KELLYD_BIN")
    if binary is not None and Path(binary).exists():
        return Path(binary)
    subprocess.run(
        ["cargo", "build", "--locked", "--bin", "kellyd"], cwd=REPO_ROOT, check=True
    )
    target = REPO_ROOT / "target" / "debug" / "kellyd"
    destination = tmp_path_factory.mktemp("bin") / "kellyd"
    shutil.copy2(target, destination)
    return destination


@pytest.fixture(scope="session", params=_topo_files(), ids=lambda p: p.name)
def kira_topo(request) -> Path:
    return request.param


@pytest.fixture(scope="session", autouse=True)
def system_requirements():
    """Stops the session before the first test if the host misses programs or kernel
    support the emulation needs, which would make the tests fail like bugs of KIRA.
    """
    problems = requirements.missing()
    if problems:
        pytest.exit(
            "the host can't run the emulation:\n  " + "\n  ".join(problems),
            returncode=pytest.ExitCode.USAGE_ERROR,
        )


@pytest.fixture(autouse=True)
def kira_logs(monkeypatch: pytest.MonkeyPatch, tmp_path: Path):
    monkeypatch.setenv(KIRANode.ENV_LOG_PATH, str(tmp_path / "log"))


@pytest.fixture(autouse=True)
def stop_daemons():
    """Stops the daemons of the networks a test created when the test ends.

    Otherwise they would keep running during the following tests and load the host.
    """
    yield
    KIRATest.close_all()


class ConnectivityHelpers:
    PING_SWEEP_MAX_PAIRS = PING_SWEEP_MAX_PAIRS
    TRACEROUTE_SWEEP_MAX_PAIRS = TRACEROUTE_SWEEP_MAX_PAIRS
    # the services `checkup_timeout` checks, by whether they answer on a node
    SERVICES: ClassVar[dict[str, Callable[[KIRANode], bool]]] = {
        "kirad": KIRANode.is_up,
        "kira-dht": lambda node: node.dht.is_up(),
        "kira-dns": KIRANode.dns_is_up,
        "kellyd": lambda node: node.api.kelly_is_up(),
    }

    def __init__(self, subtests):
        self.subtests = subtests

    def retry_sweep(  # noqa: PLR0917
        self,
        test,
        check_func,
        test_msg="check",
        fail_msg=None,
        max_attempts=3,
        verbose_traceroute_on_fail=True,
        cool_down=1.0,
        respect_connected_components=True,
        gate=True,
        max_pairs=PING_SWEEP_MAX_PAIRS,
    ):
        """
        Sweeps through all node pairs, retrying failing checks across multiple passes.

        Topologies with more than `max_pairs` pairs of different nodes get a random
        sample of that many pairs (reproducible with the seed of pytest-randomly), so
        only small topologies are swept fully. `max_pairs=None` always sweeps all pairs.
        """
        if fail_msg is None:
            fail_msg = test_msg.capitalize()

        topology = test.topology
        node_list = list(topology.nodes)
        # Only apply check function to two nodes in the same connected component
        if respect_connected_components:
            conn = dict(topology.connected_components())
            pairs = [
                (src, dst)
                for src in node_list
                for dst in node_list
                if conn[src] == conn[dst]
            ]
        else:
            pairs = [(src, dst) for src in node_list for dst in node_list]
        # a node reaches itself anyway
        pairs = [(src, dst) for src, dst in pairs if src != dst]
        if max_pairs is not None and len(pairs) > max_pairs:
            logger.info(f"{test_msg}: checking {max_pairs} of {len(pairs)} node pairs")
            pairs = random.sample(pairs, max_pairs)

        def report(pair, success):
            src, dst = pair
            with self.subtests.test(msg=test_msg, src=str(src), dst=str(dst)):
                if verbose_traceroute_on_fail and not success:
                    test.traceroute(src, dst, verbose=True)
                assert success, (
                    f"{fail_msg} {src} -> {dst} failed after {max_attempts} attempts"
                )

        return self._retry(
            pairs,
            lambda pair: check_func(*pair),
            report,
            test_msg=test_msg,
            max_attempts=max_attempts,
            cool_down=cool_down,
            gate=gate,
        )

    def checkup_timeout(self, test, service, timeout=1, gate=True):
        """Checks that `service` came up on every node within about `timeout` seconds.

        `service` is one of `SERVICES`. Each one presumes the services it depends on
        are up, so check those first: kirad before kira-dht and kellyd, kira-dht before
        kira-dns. Sweeps the nodes 3 times, a third of `timeout` apart.
        """
        check = self.SERVICES[service]
        attempts = 3

        def report(node, success):
            with self.subtests.test(msg=f"checkup {service}", n=str(node)):
                assert success, (
                    f"{service} of {node} failed to come up within {timeout} s"
                )

        return self._retry(
            list(test.topology.nodes),
            check,
            report,
            test_msg=f"checkup {service}",
            max_attempts=attempts,
            cool_down=timeout / attempts,
            gate=gate,
        )

    def _retry(  # noqa: PLR0913
        self, items, check, report, *, test_msg, max_attempts, cool_down, gate
    ):
        """Checks every item, retrying the failed ones up to `max_attempts` times in
        passes `cool_down` seconds apart; then reports each item. Returns the failed
        items; with `gate`, fails the test if any is left.
        """
        pending = list(items)
        for attempt in range(max_attempts):
            logger.debug(
                f"\n--- {test_msg.upper()} "
                f"Sweep Attempt {attempt + 1}/{max_attempts} ---"
            )
            next_pending = []
            for item in pending:
                if check(item):
                    logger.debug(
                        f"  [SUCCESS] {item} passed on attempt {attempt + 1}",
                    )
                    continue
                logger.debug(f"  [FAILED]  {item} failed, will retry")
                next_pending.append(item)

            pending = next_pending
            if not pending:
                logger.debug(
                    f"  [INFO] All checks passed early on attempt {attempt + 1}!",
                )
                break
            if attempt < max_attempts - 1:
                time.sleep(cool_down)

        logger.debug(f"\n--- Finalizing {test_msg} Subtest Reports ---")
        for item in items:
            report(item, item not in pending)

        if gate:
            assert not pending, f"{test_msg}: {len(pending)} checks failed"

        return pending

    def converge(self, test, samples=60, timeout=60.0) -> bool:
        """Waits until pings between random node pairs of the same component succeed.

        Unlike `retry_sweep` it samples the pairs, so it scales to large topologies,
        and it doesn't fail the test. Returns if a whole round of samples succeeded.
        """
        components = dict(test.topology.connected_components())
        nodes = list(test.topology.nodes)
        deadline = time.time() + timeout
        while time.time() < deadline:
            pairs = []
            for _ in range(samples):
                src = random.choice(nodes)
                same = [n for n in nodes if components[n] == components[src]]
                pairs.append((src, random.choice(same)))
            if all(self.ping_check(src, dst) for src, dst in pairs):
                return True
            time.sleep(1)
        logger.warning("network did not converge within %s s", timeout)
        return False

    @staticmethod
    def converge(test, timeout=60.0, interval=0.5):
        """Waits until every node knows its vicinity of the topology, at most `timeout`
        seconds.

        A node knows its vicinity when its vicinity graph contains all nodes and edges
        of its vicinity in the topology (like the `check` command of kiratest). The
        nodes need a moment after starting to discover their underlay neighbors and
        vicinity.
        Doesn't fail the test: the checks that follow fail if the routing doesn't
        converge. Returns whether it converged.
        """
        topology = test.topology

        def knows_vicinity(node):
            topo_node = topology.topology_nodes[topology.tid(node)]
            # a node whose API doesn't answer knows nothing
            return (
                next(topo_node.unknown_vicinity(node), None) is None
                and next(topo_node.unknown_vicinity_edges(node), None) is None
            )

        deadline = time.monotonic() + timeout
        pending = list(topology.nodes)
        while True:
            pending = [node for node in pending if not knows_vicinity(node)]
            if not pending:
                return True
            if time.monotonic() >= deadline:
                logger.warning(
                    f"{len(pending)} nodes don't know their vicinity after {timeout}s:"
                    f" {', '.join(map(str, pending))}"
                )
                return False
            time.sleep(interval)

    @staticmethod
    def ping_check(src, dst):
        if src == dst:
            return True
        return src.ping(dst.node_id.to_node_ip(), packets=1, verbose=0, timeout=1)

    @staticmethod
    def traceroute_check(test, src, dst):
        if src == dst:
            return True
        return test.traceroute(src, dst, verbose=False)


@pytest.fixture
def conn_helpers(subtests):
    return ConnectivityHelpers(subtests)
