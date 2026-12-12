---
status: proposed
date: 2026-12-10
---

# One name per DNS UPDATE

## Context and Problem Statement

Applications register names with DNS UPDATE ([ADR-0006](0006-dns-update-with-leases.md)).
RFC 2136 section 3.7 requires that an UPDATE takes effect atomically.
`kira-dns` stores the records of a name under one key of the DHT, in a pair owned by the node.
The DHT changes one key per operation; it has no transactions across keys.
How can `kira-dns` keep the atomicity of DNS UPDATE?

## Decision Drivers

* An UPDATE must take effect completely or not at all (RFC 2136, section 3.4.2).
* A failure must leave no partial registration behind.
* Keep `kira-dns` simple.

## Considered Options

* A: Any number of names per UPDATE; apply them to the DHT one after another and undo the applied ones if one fails.
* B: One name per UPDATE.

## Decision Outcome

Chosen option: **B**.
All records of the update section must have the same owner name, otherwise the UPDATE is refused (REFUSED).
The changes of the update section are applied in order to the node's pair of that name, so only their result is stored: one Put or one Delete in the DHT.

### Consequences

* Good, because each UPDATE is a single operation of the DHT, which takes effect completely or not at all.
* Good, because there is no rollback that could fail itself.
* Bad, because an application registering several names sends one UPDATE per name.

## Pros and Cons of the Options

### A: Several names with rollback

* Good, because any UPDATE is accepted.
* Bad, because undoing a change is a further operation of the DHT, which can fail or time out as well. A failed rollback leaves a partial registration.
* Bad, because other nodes can see intermediate states while the operations run.
* Bad, because a deleted record can only be restored if its value and lease were kept.

### B: One name per UPDATE

* Good, because atomicity follows from the DHT's guarantees for one key.
* Bad, because it refuses UPDATEs that are valid in RFC 2136.
