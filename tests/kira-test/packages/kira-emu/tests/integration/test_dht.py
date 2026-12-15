import random

import pytest
from kira_emu.emulation.node import DhtError, KIRANodeDht
from kira_emu.emulation.test import KIRATest

VALUE = "Psssst... This is a secret!"
KEYS = ["top", "abc", "_key_", "hello world"]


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
    comps = dict(test.topology.connected_components())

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
    comps = dict(test.topology.connected_components())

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
            assert e.value.error == f"{KIRANodeDht.INTERFACE}.Unsupported"
            assert n_fetch.dht.entry_type("dict") == "dictionary"
