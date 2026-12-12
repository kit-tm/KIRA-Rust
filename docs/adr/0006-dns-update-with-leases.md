---
status: proposed
date: 2026-12-10
---

# Register names with DNS UPDATE and RFC 9664 leases

## Context and Problem Statement

The DNS resolver of KIRA moves from kirad into its own process, `kira-dns`, on top of the DHT module.
Local applications registered further names (e.g. service names) via kirad's control socket (`register_name`, `deregister_name`).
The registration lasted as long as the application's connection.
How do applications register and remove names now, and how long does a registration last?

## Decision Drivers

* Applications should use an interface they know, without KIRA-specific bindings.
* A registration must end when its application stops, even if it crashes.
* Expired records must not be answered.
* Entries of the DHT have a lifetime granted by the root ([DHT-4](../dht-draft.md#dht-4-lifetime-policy)).

## Considered Options

* A: A dedicated interface of `kira-dns` (varlink or a control socket), registering while the connection is open.
* B: DNS UPDATE (RFC 2136) with the TTL of a record being its lifetime.
* C: DNS UPDATE (RFC 2136) with the Update Lease option (RFC 9664).

## Decision Outcome

Chosen option: **C**, because it uses the native operations of DNS and has a defined lifetime for registrations.

* An UPDATE adding an AAAA record stores it in the DHT with the requested LEASE as lifetime, without keep-alive.
* The response carries the Update Lease option with the lifetime the DHT granted as LEASE (RFC 9664, section 4.3).
  An 8-byte request (with KEY-LEASE) gets an 8-byte response. KEY records aren't stored, so KEY-LEASE is returned as requested.
* An UPDATE without Update Lease option gets the default lifetime of the DHT. Its response carries no option, so the requester learns no lifetime.
* An UPDATE deleting a record deletes it in the DHT. Deleting a missing record succeeds, as in RFC 2136.
* The application refreshes its registration before the lease expires (RFC 9664, section 5.2).
* The node's own name and the names configured at `kira-dns` (`--alias`) are kept alive by `kira-dns` itself.

### Consequences

* Good, because applications register with any DNS UPDATE client, e.g. `nsupdate`, or with DNS-SD Service Registration (RFC 9665), which builds on RFC 9664.
* Good, because a crashed application's registration expires after at most one lease.
* Good, because deleting a record deletes it in the DHT. Previously the address stayed until the value expired.
* Bad, because the application has to refresh its registration, instead of keeping a connection open.
* Bad, because ownership in the DHT is per node: applications of the same node registering the same name share one registration. A delete by one removes it for all.
* Neutral, because only AAAA records of the node's own NodeIP are accepted, one name per message ([ADR-0007](0007-one-name-per-dns-update.md)), and only from the loopback interface ([ADR-0008](0008-dns-update-from-loopback-only.md)).

### Confirmation

Unit tests of `kira-dns` check the lease in responses; the emulation test `test_dns.py` registers a service name on several nodes and resolves it.

## Pros and Cons of the Options

### A: Dedicated interface

* Good, because the registration can end with the connection.
* Bad, because applications need bindings of an interface specific to KIRA.
* Bad, because it duplicates operations DNS already has.

### B: DNS UPDATE with the TTL as lifetime

* Good, because every UPDATE client sets a TTL.
* Bad, because the TTL says how long resolvers may cache a record (RFC 1035), not how long the authoritative server keeps it.
  Using it as lifetime either makes caches keep records for hours, or expires registrations within seconds.

### C: DNS UPDATE with Update Lease option

* Good, because the lease is the lifetime of the registration at the authoritative server, separate from the TTL.
* Good, because the server may grant another lease than requested, and the requester has to use it (RFC 9664, section 4.2). The lifetime granted by the DHT maps onto it directly.
* Bad, because not every UPDATE client sends the option.

## More Information

* RFC 2136: Dynamic Updates in the Domain Name System (DNS UPDATE).
* RFC 9664: An EDNS(0) Option to Negotiate Leases on DNS Updates.
* RFC 9665: Service Registration Protocol for DNS-Based Service Discovery.
* Revisit to allow record types other than AAAA, e.g. SRV and TXT for DNS-SD. This needs rules for records that can't be checked against the NodeIP, for names in RDATA and for CNAME.
