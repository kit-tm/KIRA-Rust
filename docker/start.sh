#!/bin/sh
until [ -f /kirad/start ]
do
     sleep 5
done

# Containers have no systemd-resolved: with KIRA_DNS_RESOLV set, all lookups go to
# the DNS resolver of kirad, which relays names outside of kira.internal to the
# previous (IPv6) name server.
if [ -n "$KIRA_DNS_RESOLV" ]; then
    ip link set lo up 2>/dev/null || true
    upstream=$(awk '$1 == "nameserver" && $2 ~ /:/ { print $2; exit }' /etc/resolv.conf)
    if [ -z "$KIRA_DNS_UPSTREAM" ] && [ -n "$upstream" ] && [ "$upstream" != "::1" ]; then
        export KIRA_DNS_UPSTREAM="[$upstream]:53"
    fi
    echo "nameserver ::1" > /etc/resolv.conf
fi

# KeLLy topology discovery, waits for the varlink interface of kirad
./kellyd &
./kirad
