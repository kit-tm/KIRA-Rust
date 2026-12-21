from ns_emu.netns import Namespace

_NFT_TABLE = "nsemu"
_NFT_RULESET = f"""
table bridge {_NFT_TABLE} {{
    set blocked {{ type ifname . ether_addr; }}
    chain forward {{
        type filter hook forward priority 0; policy accept;
        oifname . ether saddr @blocked drop
    }}
}}
"""


class BridgeFilter:
    """Drops frames of chosen sources out of chosen ports of a bridge (nftables,
    `bridge` family, `forward` hook). Set up on first use.
    """

    def __init__(self, ns: Namespace) -> None:
        self.ns = ns
        self._ready = False

    def block(self, port_ifname: str, source_mac: str, blocked: bool) -> None:
        """Drops (or forwards again) the frames from `source_mac` out of the port."""
        if not self._ready:
            self.ns.run("nft", "-f", "-", stdin=_NFT_RULESET)
            self._ready = True
        action = "add" if blocked else "delete"
        self.ns.run(
            "nft",
            action,
            "element",
            "bridge",
            _NFT_TABLE,
            "blocked",
            f"{{ {port_ifname} . {source_mac} }}",
        )
