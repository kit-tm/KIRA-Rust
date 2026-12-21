"""Network namespaces and veth pairs.

The namespaces are pinned in `/var/run/netns` like with `ip netns add`, so `ip netns
exec`, `ip -n` and `nsenter` work on them. The setup is batched: one `ip -batch` creates
all namespaces, one creates all veth pairs with their ends already in the namespaces,
and one per namespace brings its interfaces up. Commands are run in a namespace by
entering it in the calling thread (`setns`) and starting them from there, unlike
`ip netns exec`, which creates a mount namespace with a copy of the whole mount table
for every command and gets slower with every pinned namespace.

Nothing else is configured: IPv6 link-local addresses come with the link, and DAD is
left at the kernel default.
"""

from ns_emu.netns.commands import (
    bring_up,
    connect,
    create,
    delete,
    for_each,
    ip_batch,
    pids,
    wait_ipv6_ready,
)
from ns_emu.netns.errors import NetnsError
from ns_emu.netns.ifname import MAX_IFNAME_LEN, valid_ifname
from ns_emu.netns.namespace import NETNS_DIR, Namespace
from ns_emu.netns.veth import Veth
