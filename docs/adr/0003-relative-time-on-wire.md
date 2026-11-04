---
status: proposed
date: 2026-10-30
---

# Relative durations on the wire, local clocks only

## Context and Problem Statement

Draft 2 (FR-2.4, FR-2.5) stores a "Stored Time" timestamp and a lifetime counted from it.
Entries move between nodes through restores. Which notion of time crosses the wire?

## Decision Drivers

* KIRA nodes have no synchronised clocks.
* The existing module already sends relative ages (`last_accessed_ms`).
* Repeated restores must not extend an entry's life by accident.

## Considered Options

* A: Absolute timestamps on the wire.
* B: Remaining lifetime as a duration on the wire. Each node computes its own deadline from a local monotonic clock.

## Decision Outcome

Chosen option: **B**.
Stored time and deadline are local only. Messages carry the requested lifetime (Store) or the remaining lifetime (Restore, Fetch, Stat).

### Consequences

* Good, because it needs no clock synchronisation.
* Good, because it matches the existing wire format.
* Bad, because transit delay makes the receiver's deadline slightly later than the sender's. Non-authoritative restores therefore never extend an existing deadline (DHT-16), or the error would accumulate.

## Pros and Cons of the Options

### A: Absolute timestamps

* Good, because there is no delay error.
* Bad, because it requires synchronised clocks and invites clock-skew attacks.

### B: Relative durations

* Good, because it is robust against skew.
* Bad, because of the small drift described above.
