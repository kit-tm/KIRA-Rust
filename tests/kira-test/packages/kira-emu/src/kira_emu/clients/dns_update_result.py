from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class DnsUpdateResult:
    """The response to a DNS UPDATE.

    `rcode` is its RCODE, e.g. `NOERROR` or `REFUSED`, and `lease` the lease in seconds
    the server granted (Update Lease option), if any.
    """

    rcode: str
    lease: int | None
