---
status: proposed
date: 2026-10-30
---

# Map string keys to NodeID-sized identifiers by hashing

## Context and Problem Statement

Draft 2 (FR-2.1) defines the key as a string. Routing needs a NodeID-sized identifier.
What identifies an entry on the wire?

## Decision Drivers

* Parity with the existing module, which hashes string keys and also accepts raw handles.
* Small, fixed-size messages.
* Applications must be able to address a DHT position directly, for example a known NodeID.

## Considered Options

* A: Send the string key and the derived ID in every RPC.
* B: Send only the ID. The application key is either a string, hashed to an ID, or a raw NodeID.

## Decision Outcome

Chosen option: **B**.
A string key is mapped to an ID with SHAKE-256, squeezed to the NodeID width.
This is the hash function of the PathIDs and of the DNS names kirad registers (`kira-dns:<fqdn>`).
A raw NodeID is used as is.
The ID is the key of an entry (FR-2.1).

### Consequences

* Good, because it keeps the two ways of the existing REST API to address an entry (`key` or `handle` parameter).
* Good, because it uses one hash function for all IDs of KIRA; the names kirad registers keep their IDs.
* Bad, because string keys map to other IDs than in the existing module, which truncates SHA-256.
* Good, because messages stay small and fixed-size.
* Good, because the string key never leaves the node.
* Bad, because two different string keys can collide on the truncated hash. The probability is negligible at NodeID width, and the effect is that they share an entry.
* Bad, because a node cannot list keys in readable form for diagnostics.

## Pros and Cons of the Options

### A: String and ID on the wire

* Good, because collisions can be detected.
* Bad, because it makes messages variable-size and larger.

### B: ID only

* Good, because it is compact and compatible.
* Bad, because collisions are undetectable.
