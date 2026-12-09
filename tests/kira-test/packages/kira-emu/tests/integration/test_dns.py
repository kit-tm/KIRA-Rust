"""Resolving the names of KIRA nodes (`<name>.kira.internal`) via the DHT.

The namespaces use the DNS resolver of their kirad (`nameserver ::1`) like the
host would, so unmodified applications (`getent`, `ping`) resolve the names.
The namespaces have no IPv4 addresses, so this also shows that it works IPv6-only.
"""

import random
import shutil
import time
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path
from subprocess import run

from kira_emu.emulation.node import control_request
from kira_emu.emulation.test import KIRATest

NETNS_ETC = Path("/etc/netns")
# `ip netns exec` bind-mounts these files over the ones in /etc
RESOLV_CONF = "nameserver ::1\noptions timeout:5 attempts:2\n"
# no nss-resolve: lookups must not go to the resolver of the host
NSSWITCH_CONF = "passwd: files\ngroup: files\nhosts: files dns\n"

# resolving may fail until the routing of the DHT has converged and the next refresh
# of the registration (every 10 s after startup) has reached the closest nodes
RESOLVE_ATTEMPTS = 15
RESOLVE_COOL_DOWN = 2.0
# the resolvers cache answers for 60 s: an answer with only some of the instances of a
# service may hide the others for that long
SERVICE_ATTEMPTS = 50
SERVICE = "xyz-service"
# nodes registering the service name and nodes resolving it
SERVICE_INSTANCES = 3
SERVICE_CLIENTS = 5


@contextmanager
def resolver_config(nodes):
    """Lets the namespaces of the nodes use the DNS resolver of their kirad."""
    created = []
    try:
        for node in nodes:
            etc = NETNS_ETC / node.id
            if not etc.exists():
                created.append(etc)
            etc.mkdir(parents=True, exist_ok=True)
            (etc / "resolv.conf").write_text(RESOLV_CONF)
            (etc / "nsswitch.conf").write_text(NSSWITCH_CONF)
        yield
    finally:
        for etc in created:
            shutil.rmtree(etc, ignore_errors=True)


def resolve_with_retries(src, name):
    for _ in range(RESOLVE_ATTEMPTS):
        if addrs := src.resolve(name):
            return addrs
        time.sleep(RESOLVE_COOL_DOWN)
    return []


def resolve_until(src, name, expected):
    """Resolves the name until the answer is the expected set of addresses."""
    addrs = []
    for _ in range(SERVICE_ATTEMPTS):
        addrs = src.resolve(name)
        if set(addrs) == expected:
            break
        time.sleep(RESOLVE_COOL_DOWN)
    return addrs


def test_dns_resolve_node_names(kirad_small_k, kira_topo, conn_helpers, subtests):
    test = KIRATest[str](kira_topo, kirad_binary=kirad_small_k)
    nodes = list(test.topology.nodes)

    # Network appears functional
    conn_helpers.checkup_timeout(test, timeout=1)
    conn_helpers.converge(test)
    conn_helpers.retry_sweep(test, conn_helpers.ping_check, test_msg="ping")
    comps = dict(test.topology.connected_components())

    with resolver_config(nodes):
        # random pairs of nodes in the same connected component (max 30)
        pairs = [
            (src, dst) for src in nodes for dst in nodes if comps[src] == comps[dst]
        ]
        pairs = random.sample(pairs, min(len(pairs), 30))

        for src, dst in pairs:
            with subtests.test(msg="resolve", src=str(src), dst=dst.fqdn):
                addrs = resolve_with_retries(src, dst.fqdn)
                assert addrs == [dst.config.ipv6], (
                    f"{src} resolved {dst.fqdn} to {addrs}, expected {dst.config.ipv6}"
                )

            if src != dst:
                with subtests.test(msg="ping by name", src=str(src), dst=dst.fqdn):
                    # via `ip netns exec`, which mounts the resolver configuration
                    # of the namespace (`exec` only enters the network namespace)
                    p = run(
                        [
                            "ip",
                            "netns",
                            "exec",
                            src.id,
                            "ping",
                            "-6",
                            "-c",
                            "1",
                            "-W",
                            "2",
                            dst.fqdn,
                        ],
                        timeout=30,
                        check=False,
                    )
                    assert p.returncode == 0, f"{src}: ping {dst.fqdn} failed"

        with subtests.test(msg="unknown name"):
            src = random.choice(nodes)
            assert src.resolve(f"does-not-exist.{src.DNS_ZONE}") == []


def test_dns_service_names(kirad_small_k, kira_topo, conn_helpers, subtests):
    """Several nodes register a service name via the control socket of their kirad."""
    test = KIRATest[str](kira_topo, kirad_binary=kirad_small_k)

    conn_helpers.checkup_timeout(test, timeout=1)
    conn_helpers.converge(test)
    conn_helpers.retry_sweep(test, conn_helpers.ping_check, test_msg="ping")

    # instances and clients in the largest connected component
    components: dict[int, list] = {}
    for node, comp in test.topology.connected_components():
        components.setdefault(comp, []).append(node)
    nodes = max(components.values(), key=len)
    instances = random.sample(nodes, min(len(nodes), SERVICE_INSTANCES))
    clients = random.sample(nodes, min(len(nodes), SERVICE_CLIENTS))
    fqdn = f"{SERVICE}.{instances[0].DNS_ZONE}"
    expected = {node.config.ipv6 for node in instances}

    with resolver_config(list(test.topology.nodes)), ExitStack() as stack:
        connections = {}
        for node in instances:
            sock, response = node.register_name(SERVICE)
            stack.enter_context(closing(sock))
            connections[node] = sock
            with subtests.test(msg="register", node=str(node)):
                assert response == {
                    "response": "name_registered",
                    "name": fqdn,
                    "node_ip": str(node.config.ipv6),
                }

        for src in clients:
            with subtests.test(msg="resolve service", src=str(src)):
                addrs = resolve_until(src, fqdn, expected)
                assert set(addrs) == expected, (
                    f"{src} resolved {fqdn} to {addrs}, expected {sorted(expected)}"
                )

        sock = connections[instances[0]]
        with subtests.test(msg="invalid name"):
            response = control_request(
                sock, {"request": "register_name", "name": "no_service"}
            )
            assert response["response"] == "error", response
        with subtests.test(msg="deregister"):
            request = {"request": "deregister_name", "name": fqdn}
            assert control_request(sock, request) == {
                "response": "name_deregistered",
                "name": fqdn,
            }
            # only once: the name is no longer registered on this connection
            assert control_request(sock, request)["response"] == "error"
