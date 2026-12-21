import json
from ipaddress import IPv6Address
from types import SimpleNamespace

from kira_emu.emulation.test import KIRATest


class Node:
    def __init__(self, name: str, address: str) -> None:
        self.address = address
        self.node_id = SimpleNamespace(to_node_ip=lambda: f"nip-{name}")

    def ip(self, *args: str) -> SimpleNamespace:
        _ = args
        info = [{"addr_info": [{"local": self.address}]}]
        return SimpleNamespace(stdout=json.dumps(info))


def test_owner_of_the_address_asked_for_also_on_the_first_lookup():
    test = SimpleNamespace(
        _link_local_owners={},
        topology=SimpleNamespace(nodes=[Node("a", "fe80::a"), Node("b", "fe80::b")]),
    )
    # the first lookup fills the cache with the addresses of all nodes
    assert KIRATest._link_local_owner(test, IPv6Address("fe80::a")) == "nip-a"  # pyright: ignore[reportArgumentType]
    assert KIRATest._link_local_owner(test, IPv6Address("fe80::b")) == "nip-b"  # pyright: ignore[reportArgumentType]
    assert KIRATest._link_local_owner(test, IPv6Address("fe80::c")) is None  # pyright: ignore[reportArgumentType]
