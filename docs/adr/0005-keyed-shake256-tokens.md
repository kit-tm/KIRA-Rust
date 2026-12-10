---
status: proposed
date: 2026-12-10
---

# Derive tokens with keyed SHAKE-256 instead of HMAC

## Context and Problem Statement

The data owner derives the token of an entry from a node-local secret and the key ID ([ADR-0001](0001-owner-generated-token.md)).
The implementation used `HMAC-SHA256(secret, key_id)`, and SHA-256 for the fingerprint of a token.
Key IDs move to SHAKE-256 ([ADR-0004](0004-key-to-id-mapping.md)), the hash function of the PathIDs and of the DNS names kirad registers.
Which keyed construction should derive the token, so that the DHT module relies on SHAKE-256 only?

## Decision Drivers

* One hash function for all identifiers and credentials of KIRA.
* A construction that is secure as a MAC: without the secret, no one can derive the token of a key.
* Few dependencies, maintained by a trusted organisation.

## Considered Options

* A: HMAC with SHAKE-256.
* B: KMAC256 (NIST SP 800-185).
* C: Keyed SHAKE-256: `SHAKE-256(secret ‖ key_id)`, squeezed to 32 bytes.
* D: Keep HMAC-SHA256.

## Decision Outcome

Chosen option: **C**, because it is a sound MAC with SHAKE-256 alone and needs no further dependency.
The fingerprint of a token is `SHAKE-256(token)`, squeezed to 32 bytes.

### Consequences

* Good, because the module uses SHAKE-256 only: the dependencies `sha2` and `hmac` of `kira-dht-core` are dropped.
* Good, because the secret has a fixed length (32 bytes), so the boundary between secret and key ID is unambiguous.
* Bad, because it is no named standard: unlike KMAC, it has no domain separation by a customisation string.
  Tokens and fingerprints have inputs of different lengths (46 and 32 bytes) and never serve each other's purpose, so this is acceptable.
* Bad, because tokens differ from those of HMAC-SHA256: entries stored before the change can't be changed by their owner until they expire.

### Confirmation

Known-answer tests in `kira-dht-core/src/token.rs` check SHAKE-256 against FIPS 202 (`"abc"`) and the token and fingerprint against Python's `hashlib.shake_256`.

## Pros and Cons of the Options

### A: HMAC with SHAKE-256

* Bad, because HMAC (RFC 2104) is defined for hash functions with a fixed output length and block size.
  SHAKE-256 is an extendable-output function (XOF) of variable output length, so HMAC-SHAKE is no defined construction.
  The `hmac` crate of RustCrypto doesn't accept an XOF either.

### B: KMAC256

KMAC is the standardised MAC built on cSHAKE (NIST SP 800-185).

* Good, because it is a named standard with domain separation (customisation string) and length encoding.
* Bad, because the RustCrypto organisation currently maintains no KMAC implementation
  (see [RustCrypto/MACs#133](https://github.com/RustCrypto/MACs/issues/133)).
  It would need a crate from elsewhere, or an own implementation of cSHAKE's encoding.

### C: Keyed SHAKE-256

* Good, because SHAKE-256 isn't susceptible to length extension: as a sponge construction, its output reveals nothing of the inner state (the capacity) needed to continue absorbing.
  HMAC exists to prevent length extension of Merkle–Damgård hashes like SHA-256, so prefixing the key is enough for a sponge, as the Keccak authors state.
* Good, because the `shake` crate is already used for PathIDs.
* Bad, because it lacks the domain separation of KMAC (see Consequences).

### D: Keep HMAC-SHA256

* Good, because it is a well-known standard and already implemented.
* Bad, because the module keeps a second hash function next to SHAKE-256.

## More Information

* NIST FIPS 202: SHA-3 Standard: Permutation-Based Hash and Extendable-Output Functions.
* NIST SP 800-185: SHA-3 Derived Functions: cSHAKE, KMAC, TupleHash and ParallelHash.
* G. Bertoni, J. Daemen, M. Peeters, G. Van Assche: *Cryptographic sponge functions*, on keyed sponges as MACs.
* Revisit if RustCrypto publishes a KMAC crate: switching to KMAC256 changes all tokens again.
