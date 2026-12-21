from __future__ import annotations

import socket
import struct
from ipaddress import (
    IPv6Address,
)

import dns.edns
import dns.exception
import dns.message
import dns.name
import dns.query
import dns.rcode
import dns.update
from ns_emu.netns import Namespace

from kira_emu.clients.dns_update_result import DnsUpdateResult

_OPTION_UPDATE_LEASE = 2
_OPTION_LEASE_MIN_LEN = 4


def dns_update(
    ns: Namespace,
    zone: str,
    name: str,
    address: IPv6Address | None,
    *,
    lease: int | None = None,
    timeout: float = 5.0,
    port: int = 53,
) -> DnsUpdateResult:
    """Sends a DNS UPDATE of `name` to the DNS server at `[::1]:port` in `ns`.

    With an `address`, its AAAA record is added; without, the AAAA records of the
    name are deleted. `lease` is the requested lease in seconds (RFC 9664).
    """
    update = dns.update.Update(dns.name.from_text(zone, origin=dns.name.root))
    owner = dns.name.from_text(name, origin=dns.name.root)

    if address is None:
        update.delete(owner, "AAAA")
    else:
        update.add(owner, 60, "AAAA", str(address))

    if lease is not None:
        option = dns.edns.GenericOption(_OPTION_UPDATE_LEASE, struct.pack("!I", lease))
        update.use_edns(edns=0, options=[option])

    # the socket stays in the namespace it was created in
    with ns.entered():
        sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    with sock:
        response = dns.query.udp(update, "::1", timeout=timeout, port=port, sock=sock)

    granted_lease = next(
        (
            struct.unpack_from("!I", opt.to_wire())[0]
            for opt in response.options
            if opt.otype == _OPTION_UPDATE_LEASE
            and len(opt.to_wire()) >= _OPTION_LEASE_MIN_LEN
        ),
        None,
    )
    return DnsUpdateResult(dns.rcode.to_text(response.rcode()), granted_lease)
