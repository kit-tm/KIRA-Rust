"""Dropping all frames arriving at an interface (nftables, `netdev` family,
`ingress` hook), which lets a cable hang while its carrier stays.
"""

import re

from ns_emu.netns import Namespace

NFT_TABLE = "nsemu"


def _chain(ifname: str) -> str:
    return "drop_" + re.sub(r"[^A-Za-z0-9_]", "_", ifname)


def drop_ingress(ns: Namespace, ifname: str, drop: bool) -> None:
    """Drops all frames arriving at the interface, or stops dropping them."""
    chain = _chain(ifname)
    if not drop:
        ns.run("nft", "delete", "chain", "netdev", NFT_TABLE, chain)
        return
    ns.run(
        "nft",
        "-f",
        "-",
        stdin=(
            f"table netdev {NFT_TABLE} {{\n"
            f"  chain {chain} {{\n"
            f'    type filter hook ingress device "{ifname}" priority 0;'
            " policy drop;\n"
            "  }\n"
            "}\n"
        ),
    )
