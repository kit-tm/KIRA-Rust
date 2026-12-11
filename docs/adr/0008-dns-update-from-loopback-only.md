---
status: proposed
date: 2026-12-10
---

# Accept DNS UPDATE from the loopback interface only

## Context and Problem Statement

Applications register names with DNS UPDATE ([ADR-0006](0006-dns-update-with-leases.md)).
`kira-dns` may listen on addresses other nodes reach, e.g. the NodeIP when it resolves names for others.
The DHT records a node as owner of what it stores, so an UPDATE `kira-dns` accepts is stored in the name of its node.
Who may change the names of a node?

## Decision Drivers

* Only applications on the node itself register its names.
* No configuration of keys should be needed to register a name.
* Previously, only local users with access to kirad's control socket could register names.

## Considered Options

* A: TSIG (RFC 8945): UPDATEs signed with a shared key.
* B: Only UPDATEs from the loopback interface (`::1`).

## Decision Outcome

Chosen option: **B**, because remote access isn't required: other nodes register their names at their own `kira-dns`.
UPDATEs from any other source address are refused (REFUSED), on every address `kira-dns` listens on.

### Consequences

* Good, because no key has to be distributed or configured.
* Good, because a node can't register names for another node, even if `kira-dns` listens on its NodeIP.
* Bad, because every local user can register names, not only the owner and group of a socket as before.

## Pros and Cons of the Options

### A: TSIG

* Good, because it authenticates the requester, also remotely.
* Bad, because keys have to be distributed to the applications and configured at `kira-dns`.
* Bad, because remote registration isn't needed.

### B: Loopback only

* Good, because it needs no configuration.
* Bad, because it doesn't tell local users apart.

## More Information

* Revisit with TSIG if names have to be registered remotely or local users have to be told apart.
