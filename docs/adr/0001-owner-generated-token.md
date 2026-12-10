---
status: proposed
date: 2026-10-30
---

# Data owner generates the access token

## Context and Problem Statement

Draft 2 (FR-2.6, FR-3.1.2) lets the root node generate the token on the initial store and return it in the response.
The review asked: what is the advantage over the data owner generating it?

## Decision Drivers

* The data owner must be able to update its entry later, even after losing state.
* The root can change over time, so every replica needs the token anyway.
* A lost response must not lock the owner out of its own entry.

## Considered Options

* A: Root generates a random token and returns it in `StoreRsp` (draft 2).
* B: Data owner generates a random token and stores it locally.
* C: Data owner derives the token from a node-local secret and the key, for example `HMAC(secret, key_id)` or `SHAKE-256(secret ‖ key_id)`.

## Decision Outcome

Chosen option: **C**. The token is sent with every Store; the root records it on the initial store.
Option B is the fallback for nodes without a persistent secret.

### Consequences

* Good, because a lost `StoreRsp` cannot lock the owner out: the owner can recompute the token.
* Good, because nothing has to be persisted per key, and the owner can recover after a restart.
* Good, because `StoreRsp` no longer carries a secret.
* Bad, because the token is sent with every Store, not only the first. See open question 3.
* Bad, because whoever stores first claims the key (squatting). This holds for option A too and is accepted in the trusted domain.
* Bad, because ownership is bound to the node's secret, not to an application.

## Pros and Cons of the Options

### A: Root-generated

* Good, because token entropy is controlled by the receiving side.
* Bad, because a lost response loses the token.
* Bad, because the owner has to persist the token per key.

### B: Owner-generated, random

* Good, because the owner controls entropy.
* Bad, because the owner has to persist the token per key.

### C: Owner-derived

* Good, because it needs no per-key state.
* Bad, because compromising the node secret compromises all tokens of the node.
