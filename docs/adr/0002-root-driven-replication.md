---
status: proposed
date: 2026-10-30
---

# Root node drives replication

## Context and Problem Statement

Draft 2 (FR-5.1) has the storer send each Store to the root and to the *k* closest nodes.
The existing module does this: the storer first runs a FindNode lookup, then sends the Stores.
Who should create the replicas?

## Decision Drivers

* The root decides the lifetime (FR-3.1.3), and replicas must hold the same state.
* Replicas enforce access control (FR-5.3), so they must never accept what the root rejected.
* A storer is usually far from the key and does not know the *k* closest nodes.
* Fewer round trips and less traffic from the storer.

## Considered Options

* A: The storer sends the Store to the root and to the *k* closest nodes.
* B: The storer sends the Store to the root only. The root replicates after accepting it.

## Decision Outcome

Chosen option: **B**.
The root validates the Store, decides the lifetime, and relays the `Store` directly to the *k*−1 next-closest contacts from its local routing table.
A relayed `Refresh` is sent as a digest `Restore`, so replicas holding the current revision only take the new lifetime.
The root answers the storer before replication completes.

### Consequences

* Good, because replicas only receive accepted state, with the granted lifetime.
* Good, because the storer needs no FindNode lookup and no incast to *k* nodes.
* Good, because relaying the accepted `Store` adds no digest round trip before the replicas hold the value.
* Good, because the root has a dense routing table near the key, so a local lookup usually suffices.
* Bad, because data is lost if the root fails after answering and before replicating. The owner's keep-alive restores it. Open question 5 considers an optional wait for one replica.
* Bad, because replicas must trust that a relayed `Store` comes from the root. They judge this by XOR distance (DHT-2).

## Pros and Cons of the Options

### A: Storer replicates

* Good, because replicas exist as soon as the storer finishes.
* Bad, because replicas and root can disagree on lifetime and acceptance.
* Bad, because it needs an extra lookup, and the existing code has a FIXME where the lookup omits the closest node.

### B: Root replicates

* Good, because there is one authority per entry.
* Bad, because of the failure window described above.
