import re

# longest interface name Linux allows (IFNAMSIZ - 1)
MAX_IFNAME_LEN = 15
_IFNAME_RE = re.compile(r"[A-Za-z0-9_.-]+")


def valid_ifname(name: str) -> bool:
    return len(name) <= MAX_IFNAME_LEN and _IFNAME_RE.fullmatch(name) is not None
