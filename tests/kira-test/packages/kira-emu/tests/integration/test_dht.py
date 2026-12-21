import contextlib
import hashlib
import os
import random
import signal
import time

import pytest
from kira_common.domain import NodeID, key_owner
from kira_emu import netns
from kira_emu.clients import DhtClient
from kira_emu.emulation.node import DhtError, KIRANode
from kira_emu.emulation.test import KIRATest

VALUE = "Psssst... This is a secret!"
KEYS = ["top", "abc", "_key_", "hello world"]
# elements an owner writes before and after the root of their Array crashes
ELEMENTS = 20
# restore interval of the DHT modules in seconds: replicas converge within a few
RESTORE_INTERVAL = 20


def test_dht_store_fetch(kirad_small_k, kira_dht, kira_topo, conn_helpers, subtests):
    test = KIRATest[str](kira_topo, kirad_binary=kirad_small_k, dht_binary=kira_dht)
    node_list = list(test.topology.nodes)

    # Network appears functional
    conn_helpers.checkup_timeout(test, "kirad", timeout=1)
    conn_helpers.checkup_timeout(test, "kira-dht", timeout=1)
    # the nodes need a moment to discover their underlay neighbors; if the routing
    # doesn't converge, the sweep fails
    conn_helpers.converge(test)
    conn_helpers.retry_sweep(test, conn_helpers.ping_check, test_msg="ping")
    comps = dict(test.logical.connected_components())

    for key in KEYS:
        # Choice random nodes as store/fetch targets
        n_store = random.choice(node_list)

        # Pick 30 % of the nodes randomly (max 30)
        ns_fetch = random.sample(node_list, min(round(0.3 * len(node_list)), 30))
        ns_fetch = filter(lambda n_fetch: comps[n_fetch] == comps[n_store], ns_fetch)

        with subtests.test(msg="store", src=str(n_store), key=key, value=VALUE):
            n_store.dht.store(key, VALUE)

        for n_fetch in ns_fetch:
            with subtests.test(msg="fetch", src=str(n_fetch), key=key, value=VALUE):
                fetch_res = n_fetch.dht.fetch(key)
                assert len(fetch_res) == 1, "Fetch failed"
                assert fetch_res[0] == VALUE, (
                    f"Unexpected return: Fetch '{key}'={VALUE} != res('{fetch_res[0]}')"
                )


def test_dht_entry_types(kirad_small_k, kira_dht, kira_topo, conn_helpers, subtests):
    test = KIRATest[str](kira_topo, kirad_binary=kirad_small_k, dht_binary=kira_dht)
    node_list = list(test.topology.nodes)

    conn_helpers.checkup_timeout(test, "kirad", timeout=1)
    conn_helpers.checkup_timeout(test, "kira-dht", timeout=1)
    conn_helpers.converge(test)
    conn_helpers.retry_sweep(test, conn_helpers.ping_check, test_msg="ping")
    comps = dict(test.logical.connected_components())

    n_store = random.choice(node_list)
    n_store.dht.store("list", "zero", "array", 0)
    n_store.dht.store("list", "one", "array", 1)
    n_store.dht.store("dict", "A", "dictionary", "a")
    n_store.dht.store("dict", "B", "dictionary", "b")
    n_store.dht.store("single", VALUE)

    ns_fetch = [n for n in node_list if comps[n] == comps[n_store]]
    for n_fetch in random.sample(ns_fetch, min(5, len(ns_fetch))):
        with subtests.test(msg="whole entries", src=str(n_fetch)):
            assert n_fetch.dht.get("list") == ("array", [(0, "zero"), (1, "one")])
            assert n_fetch.dht.get("dict") == ("dictionary", [("a", "A"), ("b", "B")])
            assert n_fetch.dht.get("single") == ("single", [(None, VALUE)])

        with subtests.test(msg="elements", src=str(n_fetch)):
            assert n_fetch.dht.get("list", "array", 1) == ("array", [(1, "one")])
            assert n_fetch.dht.get("dict", None, "b") == ("dictionary", [("b", "B")])

        with subtests.test(msg="type mismatch", src=str(n_fetch)):
            with pytest.raises(DhtError) as e:
                n_fetch.dht.get("dict", "array")
            assert e.value.error == f"{DhtClient.INTERFACE}.Unsupported"
            assert n_fetch.dht.entry_type("dict") == "dictionary"


def _key_id(key: str) -> bytes:
    """The key ID of an application key (ADR-0004)."""
    return hashlib.shake_256(key.encode("utf-8")).digest(NodeID.LENGTH)


def _crash(node: KIRANode) -> None:
    """Kills kirad and kira-dht of the node at once, like on a crash."""
    node.dht.close()
    node.stop_kirad(kill=True)
    for pid in node.select_dht(netns.pids([node])[node.id]):
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGKILL)


def _store_element(owner: KIRANode, key: str, index: int, timeout: float) -> None:
    """Writes the element `index` of the Array, retrying while the overlay heals."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            owner.dht.store(key, str(index), "array", index)
            return
        except DhtError:
            if time.monotonic() > deadline:
                raise
            time.sleep(1)


def _read(reader: KIRANode, key: str, expected, timeout: float):
    """Reads the entry until it is `expected` or `timeout` passed.

    Returns the last read: the type and elements, or the error.
    """
    deadline = time.monotonic() + timeout
    while True:
        try:
            read = reader.dht.get(key)
        except DhtError as e:
            read = e.error
        if read == expected or time.monotonic() > deadline:
            return read
        time.sleep(1)


def test_dht_array_elements_survive_a_root_crash(  # noqa: PLR0913, PLR0917
    kirad_small_k, kira_dht, kira_topo, conn_helpers, subtests, monkeypatch
):
    """An owner writes the elements of an Array one by one: every reader gets all
    of them, also after the root of the key crashed and the owner wrote more.

    An Array is one unit whose elements the root replicates one by one, so a replica
    or a new root missing an element must not hold the Array's revision without it.
    Replicas that the new root doesn't replicate to converge by re-replication, within a
    few restore intervals.
    """
    monkeypatch.setenv("KIRA_DHT_RESTORE_INTERVAL", str(RESTORE_INTERVAL))
    test = KIRATest[str](kira_topo, kirad_binary=kirad_small_k, dht_binary=kira_dht)
    node_list = list(test.topology.nodes)

    conn_helpers.checkup_timeout(test, "kirad", timeout=1)
    conn_helpers.checkup_timeout(test, "kira-dht", timeout=1)
    conn_helpers.converge(test)
    conn_helpers.retry_sweep(test, conn_helpers.ping_check, test_msg="ping")
    comps = dict(test.topology.connected_components())

    key = "elements"
    root_id = key_owner(_key_id(key), [n.node_id for n in node_list])
    root = next(n for n in node_list if n.node_id == root_id)
    others = [n for n in node_list if comps[n] == comps[root] and n != root]
    if len(others) < 2:
        pytest.skip("the root and the owner need another node to fail over to")
    owner = random.choice(others)
    readers = random.sample(others, min(10, len(others)))

    expected = []
    for index in range(ELEMENTS):
        _store_element(owner, key, index, timeout=10)
        expected.append((index, str(index)))
    for reader in readers:
        with subtests.test(msg="before the crash", src=str(reader)):
            assert _read(reader, key, ("array", expected), timeout=10) == (
                "array",
                expected,
            )

    _crash(root)
    for index in range(ELEMENTS, 2 * ELEMENTS):
        _store_element(owner, key, index, timeout=120)
        expected.append((index, str(index)))
    for reader in readers:
        with subtests.test(msg="after the crash", src=str(reader)):
            timeout = 4 * RESTORE_INTERVAL
            assert _read(reader, key, ("array", expected), timeout) == (
                "array",
                expected,
            )
