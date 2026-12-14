FROM kirad:latest

# kirad, kira-dht and kira-dns run from the base image (docker/Dockerfile.supervisord)
# dnsutils: nsupdate (registration) and dig (tunnel setup)
# python3-requests: the client of the dice-roll service
RUN apt update && \
    apt install -y \
        dnsutils \
        python3 \
        python3-requests \
    && rm -rf /var/lib/apt/lists/*

# registers the IPv4 address of the node in kira-dns
COPY dns-registration.conf /etc/supervisor/conf.d/dns-registration.conf
COPY dns-registration.sh dns-registration.sh

# sets up the 4in6 tunnels to the nodes in V4_TUNNEL_HOSTS
COPY dns-v4-tunnel-setup.conf /etc/supervisor/conf.d/dns-v4-tunnel-setup.conf
COPY dns-v4-tunnel-setup.sh dns-v4-tunnel-setup.sh
