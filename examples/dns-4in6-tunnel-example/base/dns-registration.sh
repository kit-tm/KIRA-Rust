#!/usr/bin/env bash
set -euo pipefail

# Registers the IPv4 address of this node (KIRA_IPV4) as A record in the DHT, via
# DNS UPDATE to the local DNS resolver kira-dns (see docs/dns.md of the repository).
#
# The A record is registered under the name of the node (its host name) and the
# further names in KIRA_DNS_ALIASES (comma-separated), e.g. `roll`. kira-dns itself
# registers the NodeIP (AAAA) under the same names.
#
# nsupdate requests no lease, so the records get the default lifetime of the DHT
# (4 h): They are registered again every 30 minutes.

readonly CONFIG_FILE="${KIRA_DNS_CONFIG:-/etc/kira/kira-dns.env}"
reload_requested=0

load_config() {
    # clear previous values so removed settings do not persist across reloads
    unset KIRA_DNS_ZONE KIRA_IPV4 KIRA_DNS_ALIASES RENEW RETRY

    if [[ -f "$CONFIG_FILE" ]]; then
        source "$CONFIG_FILE"
    fi

    : "${KIRA_DNS_ZONE:=kira.internal}"
    : "${RENEW:=1800}"
    : "${RETRY:=5}"

    fqdns=("$(hostname -s).${KIRA_DNS_ZONE}")
    if [[ -n "${KIRA_DNS_ALIASES:-}" ]]; then
        IFS=',' read -ra aliases <<<"$KIRA_DNS_ALIASES"
        for alias in "${aliases[@]}"; do
            fqdns+=("${alias%".$KIRA_DNS_ZONE"}.${KIRA_DNS_ZONE}")
        done
    fi
}

# replaces the A records of this node under the name
register() {
    local fqdn="$1"
    nsupdate <<EOF
server ::1 53
zone ${KIRA_DNS_ZONE}
update delete ${fqdn} A
update add $1 60 A ${KIRA_IPV4}
send
EOF
}

interrupt_sleep() {
    kill $(jobs -p) 2>/dev/null || true
}

# exit immediately on SIGTERM of supervisord (instead of waiting for sleep to finish)
trap 'interrupt_sleep; exit 0' TERM INT
trap 'reload_requested=1; interrupt_sleep' HUP

load_config

while true; do
    if ((reload_requested)); then
        echo "Reloading configuration from ${CONFIG_FILE}"
        load_config
        reload_requested=0
    fi

    if [[ -z "${KIRA_IPV4:-}" ]]; then
        echo "No KIRA_IPV4 configured; waiting for SIGHUP"
        sleep infinity &
        wait $! || true
        continue
    fi

    for fqdn in "${fqdns[@]}"; do
        # fails until kirad, kira-dht and kira-dns run and the DHT is reachable
        until register "$fqdn"; do
            sleep "$RETRY"
        done
        echo "Registered ${fqdn} A ${KIRA_IPV4}"
    done

    sleep "$RENEW" &
    wait $! || true
done
