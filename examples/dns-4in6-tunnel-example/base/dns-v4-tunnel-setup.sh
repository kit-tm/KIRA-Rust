#!/usr/bin/env bash
set -euo pipefail

# Sets up a 4in6 tunnel to each of the nodes in V4_TUNNEL_HOSTS (names separated by
# colons), e.g. `c1.kira.internal:c2.kira.internal`.
#
# The IPv4 and IPv6 addresses of the remote endpoints are resolved via kira-dns: the A
# records registered by dns-registration.sh and the NodeIPs registered by kira-dns.
#
# Prerequisites: local IPv4 in KIRA_IPV4, `nameserver ::1` in /etc/resolv.conf

: "${RETRY:=5}"

local_v4=$KIRA_IPV4

if [[ -z "${KIRA_IPV4:-}" || -z "${V4_TUNNEL_HOSTS:-}" ]]; then
    echo "KIRA_IPV4 or V4_TUNNEL_HOSTS not set, skipping 4in6 tunnels"
    exit 0
fi

# the NodeIP, assigned by kirad
# TODO: Use kirad's varlink interface
until local_v6=$(ip -6 addr show | grep -oP '(?<=inet6 )fc00[0-9a-f:]*' | head -1 || true) &&
    [[ -n "$local_v6" ]]; do
    sleep "$RETRY"
done

awk '/inet6 fc00/ && !found { sub(/\/.*/, "", $2); print $2; found=1 }')

# the last address record of the answer (after CNAME records, if any)
resolve() {
    local fqdn="$1"
    local record_type="$2"
    dig +short "$fqdn" "$record_type" | grep -v '\.$' | tail -1
}

IFS=':' read -a tunnel_hosts <<<"$V4_TUNNEL_HOSTS"
for host in "${tunnel_hosts[@]}"; do
    # resolving fails until the remote node registered its names
    until remote_v4=$(resolve "$host" A) && [ -n "$remote_v4" ] &&
        remote_v6=$(resolve "$host" AAAA) && [ -n "$remote_v6" ]; do
        sleep "$RETRY"
    done

    # Linux interface names are capped at 15 characters
    tunnel_name="tunnel-${host%%.*}"
    tunnel_name="${tunnel_name:0:15}"

    # prune tunnel existing from a previous run
    ip tunnel del "$tunnel_name" 2>/dev/null || true

    echo "Setting up 4in6 tunnel from $local_v4 -> $local_v6 => $remote_v6 -> $remote_v4"
    ip tunnel add "$tunnel_name" mode ip4ip6 local "$local_v6" remote "$remote_v6"
    ip link set dev "$tunnel_name" up
    ip addr add "${local_v4}/32" dev "$tunnel_name"
    ip route add "${remote_v4}/32" dev "$tunnel_name"
done
