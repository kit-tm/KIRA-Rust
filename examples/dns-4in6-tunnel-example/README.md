# KIRA Example with DNS over the DHT and 4in6 tunnels

Setup with inline explanations is in [example.py](./example.py)

This example features 3 types of nodes:
- base (image: `kira-example-base`)
- server (image: `kira-example-server`)
    - runs an HTTP service with a dice-roll endpoint
    - registers as `roll.kira.internal`
- client (image: `kira-example-client`)
    - queries the dice-roll service repeatedly via IPv4

## Building and running
### Dependencies
- Installed docker
- Installed [Containernet](https://containernet.github.io/#installation)
  Additionally one has to configure the docker daemon to enable ipv6: [like instructed here](https://docs.docker.com/config/daemon/ipv6/).
- Built base kira image `kirad` with kirad, kira-dht and kira-dns
  (`make build-image-supervisord` in the repository root)

### Building
```shell
make build-images
```

### Running
```shell
./example.py
```

### Testing
You should now have a containernet CLI. Wait some time (about 30 s) for the network to
converge and the names to be registered. You can now test stuff:

curl the service on the server (`roll.kira.internal`) via IPv6:
```
d4 curl -6 -v http://roll.kira.internal/ # s1.kira.internal also works
```

This should fail as `d4` has no IPv4 tunnel set up:
```
d4 curl -4 -v http://roll.kira.internal/
```

Client `c1` has though:
```
c1 curl -4 roll.kira.internal # s1.kira.internal also works
```

The records of a name are in the DHT, registered by kira-dns (AAAA) and by
`dns-registration.sh` (A):
```
d4 dig +short roll.kira.internal AAAA
d4 dig +short roll.kira.internal A
```

## Base Image (in [./base])
The base image `kirad` (see [docker/Dockerfile.supervisord](../../docker/Dockerfile.supervisord))
runs multiple services using supervisord:
- the KIRA routing daemon (kirad)
- the DHT module (kira-dht)
- the DNS resolver (kira-dns) on `[::1]:53`, which resolves the names of the zone
  `kira.internal` via the DHT and registers the own NodeIP (AAAA) under
  `<hostname>.kira.internal` and the names in `KIRA_DNS_ALIASES`
  (see [docs/dns.md](../../docs/dns.md))

The image of the example adds:
- a registration script registering the IPv4 address of the node (`KIRA_IPV4`) as A
  record under the same names with DNS UPDATE (`nsupdate`) to kira-dns
  [./base/dns-registration.sh](./base/dns-registration.sh)
- an IPv4 tunneling script that sets up 4in6 tunnels to the nodes in `V4_TUNNEL_HOSTS`,
  resolving their IPv4 and IPv6 addresses via kira-dns
  [./base/dns-v4-tunnel-setup.sh](./base/dns-v4-tunnel-setup.sh)

## Extending the base image
If you want to run additional software inside the containers refer to the server-Dockerfile: [./server/Dockerfile](./server/Dockerfile)
