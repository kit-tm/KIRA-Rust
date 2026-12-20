# Node Names (`*.kira.internal`)

KIRA addresses are derived from random NodeIDs and are hard to remember.
Therefore every node registers a name for its NodeIP in the KIRA DHT and runs a
small DNS resolver, `kira-dns`, that looks up names of the zone `kira.internal` in the DHT.
Applications that know nothing about KIRA can use these names directly:

```sh
ssh k12.kira.internal
ping k12.kira.internal
```

Everything works with IPv6 only: the resolver only listens on IPv6 addresses,
only answers AAAA records and only relays to IPv6 upstream servers.

## How it works

`kira-dns` is a process of its own next to `kirad` and the DHT module `kira-dht`:

```text
app ──getaddrinfo──▶ systemd-resolved ──~kira.internal──▶ kira-dns ([::1]:53) ──varlink──▶ kira-dht ──▶ KIRA DHT
                     (or /etc/resolv.conf: nameserver ::1)        │
app ──DNS UPDATE (RFC 2136)───────────────────────────────────────┘
kira-dns ──varlink GetNodeId──▶ kirad (NodeID and NodeIP of this node)
```

- **Registration:** `kira-dns` asks `kirad` for the NodeID and NodeIP of the node (via its
  northbound varlink interface) and stores the NodeIP under `<name>.<zone>` in the DHT.
  `<name>` is `--name` or the host name (up to the first dot).
  The registration has a lifetime of 1 h and is renewed every 10 min (at most half of
  the lifetime the DHT granted), so it expires within the lifetime once `kira-dns` stops.
  On a clean stop, `kira-dns` removes it right away.
  Failed registrations, e.g. while the node is still isolated, are retried with
  exponential backoff (up to 30 s). If `kirad` restarts with another NodeID or NodeIP,
  the names of the previous one are removed and the names registered for the new one.
- **Resolution:** the resolver answers queries for names of the zone:

  | Query                                  | Answer                                                  |
  |----------------------------------------|---------------------------------------------------------|
  | AAAA of a registered name              | all registered NodeIPs (TTL 60 s)                       |
  | A (or other types) of a registered name| NOERROR without records (NODATA), SOA for negative caching |
  | unregistered name                      | NXDOMAIN (TTL 10 s)                                     |
  | DHT lookup failed (e.g. isolated node) | SERVFAIL                                                |
  | name outside the zone                  | relayed to `--upstream`, otherwise REFUSED              |

  The own name is answered without DHT lookup, other answers are cached for their TTL.
  DHT lookups time out after 4 s, below the 5 s timeout of the glibc resolver.
- **DHT encoding:** the application key is `kira-dns:<name>.<zone>` (lowercase, no
  trailing dot), which the DHT module maps to a key ID with SHAKE-256
  ([ADR-0004](adr/0004-key-to-id-mapping.md)). The entry is a dictionary with one pair
  per node: its identifier is the NodeID of the node (hexadecimal), its value one type
  byte (`0x01` = AAAA) followed by the 16 bytes of the address. Each node owns its pair,
  so several nodes can register the same name.

## Service Names

Besides its own name, a node can register its NodeIP under further names. Several nodes
registering the same name, e.g. the instances of a service, form a simple service
rendezvous: the name resolves to the NodeIPs of all of them.

```sh
ssh xyz-service.kira.internal   # any of the nodes offering the service
```

- **Static:** `--alias xyz-service,backup` registers the names while `kira-dns` runs,
  like the node's name.
- **By applications:** a local application registers a name with a DNS UPDATE
  (RFC 2136) to `kira-dns`, with the requested lifetime in the Update Lease option
  (RFC 9664, [ADR-0006](adr/0006-dns-update-with-leases.md)):

  ```sh
  nsupdate -6 <<'EOF'
  server ::1 53
  zone kira.internal
  update add xyz-service.kira.internal 60 AAAA fc00:…   # the node's own NodeIP
  send
  EOF
  ```

  The response carries the lease the DHT granted (at most its maximum lifetime, 7 d by
  default). The application registers the name again before it expires, e.g. after
  80 % of it (RFC 9664). An update without Update Lease option gets the default lifetime
  of the DHT (4 h), and its response carries no lease (see RFC 6891 section 7).
  `nsupdate` doesn't send the option, so it is meant for trying things out.
  The registration expires with its lease, also if the application crashes.

  Deleting the AAAA records of the name (`update delete xyz-service.kira.internal AAAA`
  or `update delete xyz-service.kira.internal`) removes the registration from the DHT.
  Deleting a name that isn't registered succeeds, as in RFC 2136.

  The TTL of the record (60 s above) is ignored: answers always have a TTL of 60 s.

Names may have several labels below the zone (`api.xyz-service.kira.internal`);
`--alias` also takes them relative to the zone.
The resolvers cache answers for 60 s, so instances that registered after an answer
appear up to 60 s later on a node that resolved the name before, and deleted ones
disappear up to 60 s later. An answer holds about 40 addresses at most.

### Restrictions of DNS UPDATE

`kira-dns` is no general authoritative server for the zone. It accepts an update only
if it

| Restriction                                                        | Otherwise          |
|--------------------------------------------------------------------|--------------------|
| comes from the loopback interface (`::1`, [ADR-0008](adr/0008-dns-update-from-loopback-only.md)) | REFUSED |
| is for the zone `kira.internal` (class IN, type SOA in the zone section) | NOTAUTH (FORMERR for another type or class) |
| changes names within the zone, but not the zone itself                | NOTZONE, REFUSED |
| changes a single name ([ADR-0007](adr/0007-one-name-per-dns-update.md)) | REFUSED       |
| adds only AAAA records with the node's own NodeIP                     | REFUSED            |
| has no prerequisites                                                  | NOTIMP             |
| doesn't change the node's own name or the `--alias` names             | REFUSED            |
| has a valid name (letters, digits and hyphens, 63 bytes per label)    | REFUSED            |

An update with several changes of the one name applies the last one, as RFC 2136
applies them in order. Deletes of records other than AAAA change nothing.
SERVFAIL means the DHT didn't store or delete the entry (e.g. isolated node, DHT module
not running), or `kira-dns` doesn't know the NodeIP yet because `kirad` isn't running.

Ownership in the DHT is per node: applications of the same node registering the same
name share one registration, and a delete by one removes it for all of them.

## Options

| Option              | Environment          | Default                                     | Description                                                    |
|---------------------|----------------------|---------------------------------------------|----------------------------------------------------------------|
| `--name <label>`    | `KIRA_DNS_NAME`      | host name                                   | Name registered for this node                                  |
| `--alias <names>`   | `KIRA_DNS_ALIASES`   | none                                        | Further names (comma-separated), e.g. service names, see [Service Names](#service-names) |
| `--zone <zone>`     | `KIRA_DNS_ZONE`      | `kira.internal`                             | Zone resolved via the DHT (must be the same on all nodes)      |
| `--listen <addrs>`  | `KIRA_DNS_LISTEN`    | `[::1]:53`                                  | Comma-separated IPv6 socket addresses of the resolver          |
| `--upstream <addr>` | `KIRA_DNS_UPSTREAM`  | none                                        | IPv6 DNS server for names outside the zone, e.g. `[2001:db8::53]:53` |
| `--dht <addr>`      | `KIRA_DNS_DHT`       | `unix:/run/edu.kit.tm.telematics.kira.dht`  | Varlink address of the DHT module                              |
| `--kirad <addr>`    | `KIRA_DNS_KIRAD`     | `unix:/run/edu.kit.tm.telematics.kira`      | Varlink address of kirad's northbound interface                |

The log level is set with `RUST_LOG` (default `info`).

The resolver doesn't listen on the NodeIP by default, since it would be an open resolver for
the whole KIRA network then. Updates are only accepted from the loopback interface anyway.
Binding port 53 requires `CAP_NET_BIND_SERVICE`.
If binding fails (e.g. the loopback interface is down), `kira-dns` logs an error and retries.

## Host integration

`make install` and the Debian package install the unit `kira-dns.service`
([template](../pkg/kira-dns/kira-dns.service.m4)), started with
`systemctl enable --now kira-dns.service`. Set options with environment variables in a
drop-in (`systemctl edit kira-dns.service`), e.g. `Environment="KIRA_DNS_ALIASES=xyz-service"`.

### Hosts with systemd-resolved

`make install` and the Debian package install the drop-in
[`/etc/systemd/resolved.conf.d/kira.conf`](../pkg/kira-resolved.conf):

```ini
[Resolve]
DNS=::1
Domains=~kira.internal
```

`~kira.internal` is a routing domain: systemd-resolved sends queries for `*.kira.internal`
to `kira-dns`, other names keep using the normal DNS servers.

Note: systemd-resolved also sends queries that don't match any routing domain to the
globally configured DNS servers, in parallel with the DNS servers of the links
(see `systemd-resolved.service(8)`). `kira-dns` refuses those queries immediately, so the
answers of the other DNS servers are used. If your DNS servers are configured globally
in `resolved.conf` as well, `::1` is added to them; consider configuring them per link
instead.

Check the setup with:

```sh
resolvectl query k12.kira.internal
resolvectl query example.org  # must still be answered by the normal DNS servers
```

If `[::1]:53` is used by another DNS server (e.g. dnsmasq), use another port with
`--listen '[::1]:5353'` and `DNS=[::1]:5353` in the drop-in.

### Hosts without systemd-resolved (containers, minimal systems)

Let `kira-dns` resolve all names: put `nameserver ::1` into `/etc/resolv.conf` and start
`kira-dns` with `--upstream '[<IPv6 of your DNS server>]:53'` for all other names.
The loopback interface must be up so that `::1` exists.

### Emulation

`kiratest` and the integration tests start `kira-dns` next to `kira-dht` on every node
(`--dns-binary`, `--no-dns`), with the node's name from the topology. The tests register
names with `KIRANode.register_name` and `deregister_name`, which send DNS UPDATEs.

## Limitations

- **Stale addresses:** a node restarting with a new random NodeID while `kira-dns` is
  stopped leaves its previous NodeIP registered under its name until the registration
  expires (at most 1 h for the names of `kira-dns`, the granted lease for names of
  applications). The resolver returns all addresses, so clients try them one after another.
  Use a fixed NodeID (`--root-id`/`NODE_ID`) to avoid this.
- **No authentication:** every node can register every name in the DHT.
  `kira-dns` only restricts which names applications of its own node register.
- **AAAA only:** other record types (e.g. SRV and TXT for DNS-SD) cannot be registered.
- **UDP only:** responses are limited to 512 bytes (1232 bytes with EDNS(0)).
  Addresses not fitting into a response are left out.
