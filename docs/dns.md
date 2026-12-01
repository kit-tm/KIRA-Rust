# Node Names (`*.kira.internal`)

KIRA addresses are derived from random NodeIDs and are hard to remember.
Therefore every `kirad` registers a name for its NodeIP in the KIRA DHT and runs a
small DNS resolver that looks up names of the zone `kira.internal` in the DHT.
Applications that know nothing about KIRA can use these names directly:

```sh
ssh k12.kira.internal
ping k12.kira.internal
```

Everything works with IPv6 only: the resolver only listens on IPv6 addresses,
only answers AAAA records and only relays to IPv6 upstream servers.

## How it works

```text
app ──getaddrinfo──▶ systemd-resolved ──~kira.internal──▶ kirad DNS ([::1]:53) ──fetch──▶ KIRA DHT
                     (or /etc/resolv.conf: nameserver ::1)
kirad (startup) ──store <name>.kira.internal → NodeIP──▶ KIRA DHT (refreshed periodically)
```

- **Registration:** after startup, `kirad` stores its NodeIP under `<name>.<zone>`.
  `<name>` is `--dns-name` or the host name (up to the first dot).
  While the node is still isolated, the registration is retried with exponential backoff
  (up to 30 s). Afterwards the node stores the value again, every 10 s during the first
  two minutes and then with doubling intervals up to every 10 min. A store right after
  startup only reaches the few nodes known at that time, and until the routing has
  converged, requests may end at nodes that only believe to be closest to the key.
  The refreshes move the value to the closest nodes once the routing has converged (or
  partitions merged), and they keep it from expiring (values expire 4 h after their
  last access). In a freshly started network, a name may therefore only resolve once a
  refresh after the convergence has reached the closest nodes, i.e., up to about 10 s
  later.
- **Resolution:** the resolver answers queries for names of the zone:

  | Query                                  | Answer                                                  |
  |----------------------------------------|---------------------------------------------------------|
  | AAAA of a registered name              | all registered NodeIPs (TTL 60 s)                       |
  | A (or other types) of a registered name| NOERROR without records (NODATA), SOA for negative caching |
  | unregistered name                      | NXDOMAIN (TTL 10 s)                                     |
  | DHT lookup failed (e.g. isolated node) | SERVFAIL                                                |
  | name outside the zone                  | relayed to `--dns-upstream`, otherwise REFUSED          |

  The own name is answered without DHT lookup, other answers are cached for their TTL.
  DHT lookups time out after 4 s, below the 5 s timeout of the glibc resolver.
- **DHT encoding:** the key is the NodeID derived with SHAKE-256 (as for PathIDs) from
  `kira-dns:<name>.<zone>` (lowercase, no trailing dot). The value is one type byte
  (`0x01` = AAAA) followed by the 16 bytes of the address.

## Service Names

Besides its own name, a node can register its NodeIP under further names. Several nodes
registering the same name, e.g. the instances of a service, form a simple service
rendezvous: the name resolves to the NodeIPs of all of them.

```sh
ssh xyz-service.kira.internal   # any of the nodes offering the service
```

- **Static:** `--dns-alias xyz-service,backup` registers the names from startup on,
  with the same retries and refreshes as the node's name.
- **By applications:** a local application registers a name through the
  [control socket](../README.md#control-interface) of `kirad`, which stores the NodeIP
  and refreshes it as long as the connection is open:

  ```text
  → {"request":"register_name","name":"xyz-service"}
  ← {"response":"name_registered","name":"xyz-service.kira.internal","node_ip":"fc00:…"}
  → {"request":"deregister_name","name":"xyz-service"}
  ← {"response":"name_deregistered","name":"xyz-service.kira.internal"}
  ```

  Closing the connection deregisters all names registered on it, so the
  registration ends with the application. A connection can register several names.

Names are relative to the zone or end with it, and may have several labels
(`api.xyz-service`). Only the node's own NodeIP can be registered, and only local users
with access to the control socket (owner and group) can do so.

Deregistering only stops the refreshes: the DHT has no delete, so the NodeIP remains
listed until the value expires (see [Limitations](#limitations)). The resolvers cache
answers for 60 s, so instances that registered after an answer appear up to 60 s later
on a node that resolved the name before. An answer holds about 40 addresses at most.

## Options

| Option                  | Environment         | Default         | Description                                                    |
|-------------------------|---------------------|-----------------|----------------------------------------------------------------|
| `--dns-name <label>`    | `KIRA_DNS_NAME`     | host name       | Name registered for this node                                  |
| `--dns-alias <names>`   | `KIRA_DNS_ALIASES`  | none            | Further names (comma-separated), e.g. service names, see [Service Names](#service-names) |
| `--dns-zone <zone>`     | `KIRA_DNS_ZONE`     | `kira.internal` | Zone resolved via the DHT (must be the same on all nodes)      |
| `--dns-listen <addrs>`  | `KIRA_DNS_LISTEN`   | `[::1]:53`      | Comma-separated IPv6 socket addresses of the resolver          |
| `--dns-upstream <addr>` | `KIRA_DNS_UPSTREAM` | none            | IPv6 DNS server for names outside the zone, e.g. `[2001:db8::53]:53` |
| `--no-dns`              | `KIRA_NO_DNS`       |                 | Disables the resolver and the registration                     |

The resolver doesn't listen on the NodeIP by default, since it would be an open resolver for
the whole KIRA network then.
Binding port 53 requires `CAP_NET_BIND_SERVICE` (granted by the provided systemd units).
If binding fails (e.g. the loopback interface is down), `kirad` logs an error and retries.

## Host integration

### Hosts with systemd-resolved

`make install` and the Debian package install the drop-in
[`/etc/systemd/resolved.conf.d/kira.conf`](../pkg/kira-resolved.conf):

```ini
[Resolve]
DNS=::1
Domains=~kira.internal
```

`~kira.internal` is a routing domain: systemd-resolved sends queries for `*.kira.internal`
to `kirad`, other names keep using the normal DNS servers.

Note: systemd-resolved also sends queries that don't match any routing domain to the
globally configured DNS servers, in parallel with the DNS servers of the links
(see `systemd-resolved.service(8)`). `kirad` refuses those queries immediately, so the
answers of the other DNS servers are used. If your DNS servers are configured globally
in `resolved.conf` as well, `::1` is added to them; consider configuring them per link
instead.

Check the setup with:

```sh
resolvectl query k12.kira.internal
resolvectl query example.org  # must still be answered by the normal DNS servers
```

If `[::1]:53` is used by another DNS server (e.g. dnsmasq), use another port with
`--dns-listen '[::1]:5353'` and `DNS=[::1]:5353` in the drop-in.

### Hosts without systemd-resolved (containers, minimal systems)

Let `kirad` resolve all names: put `nameserver ::1` into `/etc/resolv.conf` and start
`kirad` with `--dns-upstream '[<IPv6 of your DNS server>]:53'` for all other names.
The loopback interface must be up so that `::1` exists.
In the container images, setting `KIRA_DNS_RESOLV=1` does this in
[`start.sh`](../docker/start.sh).

## Limitations

- **Stale addresses:** the DHT has no delete operation and stores multiple values per key.
  A node restarting with a new random NodeID leaves its previous NodeIP registered under
  its name, until the value expires 4 h after the last access. Fetching the name counts as
  access, so stale addresses remain while the name is in use. The resolver returns all
  addresses, so clients try them one after another.
  Use a fixed NodeID (`--root-id`/`NODE_ID`) to avoid this.
- **No authentication:** every node can register every name (in the DHT, not only via `kirad`).
- **UDP only:** responses are limited to 512 bytes (1232 bytes with EDNS(0));
  addresses not fitting into a response are left out.
