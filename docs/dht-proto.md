---
title: "The KIRA Distributed Hash Table Protocol"
subject: Protocol Specification
author: "Julius Rüberg"
date: "December 2026"
---

# Abstract

This document specifies the protocol of the Distributed Hash Table (DHT) of KIRA ([KIRA I-D]).
A DHT module next to the KIRA routing daemon (kirad) on every node stores entries under keys,
keeps every entry at the node closest to its key (the root) and at *k* nodes around it (the replicas),
and keeps them there while nodes come and go.
Data owners publish their entries at the root; the root replicates them to the replicas;
replicas synchronize among each other and hand entries over to closer nodes.
The replicated state of an entry is a state-based CRDT, so all copies of an entry converge
to the state of the root.

This specification supersedes the requirements in [`dht-draft.md`](dht-draft.md);
[Appendix A](#appendix-a-correspondence-to-the-requirements-draft) maps those requirements to it.

# Status of This Memo

Work in progress. The keywords MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are to be interpreted
as described in RFC 2119 and RFC 8174 when, and only when, they appear in all capitals.
Design decisions are recorded as architectural decision records ([MADR]) in [`adr/`](adr/).

# Table of Contents

1. [Introduction](#1-introduction)
2. [Terminology](#2-terminology)
3. [Architecture](#3-architecture)
4. [Data Model](#4-data-model)
5. [State](#5-state)
6. [Application Interface](#6-application-interface)
7. [KIRA Interface](#7-kira-interface)
8. [Messages](#8-messages)
9. [Routing of Requests](#9-routing-of-requests)
10. [Publication](#10-publication)
11. [Replication by the Root](#11-replication-by-the-root)
12. [Synchronization](#12-synchronization)
13. [Draining and Handover](#13-draining-and-handover)
14. [Merging](#14-merging)
15. [Expiry and Dislodgement](#15-expiry-and-dislodgement)
16. [Tasks](#16-tasks)
17. [Convergence](#17-convergence)
18. [Parameters](#18-parameters)
19. [Security Considerations](#19-security-considerations)
20. [Open Issues](#20-open-issues)

# 1. Introduction

KIRA is a routing architecture for control planes: every node has a NodeID, and the overlay of
kirad finds a path to any NodeID, or to the node whose NodeID is closest to an identifier by XOR
distance (R²/Kad). The DHT uses this to map a key to the node closest to it, the root of the key.

The DHT is designed for a trusted domain. Instead of certificates, ownership is proven by a token
that only the data owner can derive ([ADR-0001](adr/0001-owner-generated-token.md)).

Its design follows RELOAD ([RFC 6940]) for the data model and Kademlia ([Kademlia paper]) for
maintenance, with two deviations:

* **Root-driven replication** ([ADR-0002](adr/0002-root-driven-replication.md)): the data owner
  only talks to the root; the root validates every change and pushes it to the replicas. The root
  is the single point of order per key, which makes conflict resolution trivial.
* **No loss on handover**: a node only drops an entry it is neither root nor replica of after a
  closer node confirmed that it holds the entry ([Section 13](#13-draining-and-handover)).

# 2. Terminology

Key
: An application-chosen string. It is mapped to a **key ID**, an identifier of NodeID size
  ([ADR-0004](adr/0004-key-to-id-mapping.md)). Distances are XOR distances between IDs.

Entry
: What a key maps to: one of three types ([Section 4](#4-data-model)).

Element
: A value within an entry, addressed by a selector.

Unit
: The part of an entry that carries one set of metadata: the whole entry for Single and Array
  entries, one pair for Dictionary entries. Units are what the protocol versions, merges and expires.

Data owner
: The node that created a unit. Only it can change the unit.

Requester
: A node that reads an entry.

Contact
: A node that kirad of this node knows a path to. A contact is valid while kirad considers it reachable.

Closest contacts, `closest(id, n)`
: The *n* valid contacts closest to an ID, ordered by distance.

Root
: The root of a key, from a node's view: the node itself if no valid contact is closer to the key.

Replica
: A node is a replica of a key if it is the root, or if the closest node to the key it knows is in
  its neighborhood and at most *k* of its valid contacts are closer to the key than itself
  ([Section 5.4](#54-replica-decision)). *k* is the redundancy factor
  ([Section 18](#18-parameters)).

Neighborhood
: The `bucket_size` closest contacts of a node to its own NodeID.

Authoritative sender
: From a receiver's view, the sender of a message is authoritative for a key if neither the receiver
  nor any of its valid contacts is closer to the key than the sender: the sender is the root.

Publication
: What the data owner sends to the root to change an entry or keep it alive.
  An **update** changes an entry: a **write** sets a value, a **delete** replaces it by a tombstone.
  A **refresh** extends the lifetime only. Updates and refreshes are re-sent by the data owner
  over time (**republishing**), which keeps entries alive ([Section 10](#10-publication)).

Replication
: The root pushing an accepted update to the replicas ([Section 11](#11-replication-by-the-root)).

Synchronization (sync)
: Replicas and other holders of an entry exchanging its state, to repair what churn and loss
  break ([Section 12](#12-synchronization)). A **digest** describes the units of an entry without
  their values; the receiver **pulls** the values it lacks. Synchronization comes in four forms:
  * **seeding**: the root gives an entry to a contact that appeared among the replicas, also to a
    contact closer than itself, the new root;
  * **forwarding**: a holder passes an entry it received on towards the root;
  * **re-replication**: replicas periodically exchange digests of their entries;
  * **handover**: a node that is neither root nor replica of an entry passes it to its closest
    contact to the key, see draining.

Draining
: The state of an entry that a node is neither root nor replica of, kept until the closest contact
  confirmed that it holds the entry ([Section 13](#13-draining-and-handover)).

Dislodged
: The state of an entry that a node is no replica of and that a closer node confirmed to hold.
  It is deleted soon ([Section 15](#15-expiry-and-dislodgement)).

Reactive task, periodic task
: Work triggered by an event (a message, a contact change, an application call),
  resp. by a timer ([Section 16](#16-tasks)).

# 3. Architecture

Three components on every node take part, each with its own interface and level of abstraction:

```
  +-------------+
  | Application |   holds: nothing the DHT relies on
  +------+------+
         |  Application interface (Section 6): put / get / stat / delete / dump
         |  abstraction: keys, typed entries, lifetimes; no roles, revisions or tokens
  +------v------+                                       +------------+
  | DHT module  |<----- DHT protocol (Sections 8-15) --->| DHT module |
  | - data owner|       abstraction: key IDs, units,    +------------+
  | - holder    |       revisions, tokens, roles;
  +------^------+       UDP over KIRA's fast forwarding
         |  KIRA interface (Section 7): own node, contact notifications
         |  abstraction: NodeIDs, contacts, reachability
  +------+------+
  |    kirad    |   holds: the overlay (routing table, paths)
  +-------------+
```

* The **application** sees a key-value store with ownership. It does not see roles, replicas,
  revisions or tokens, except that `dump` shows the holding state for diagnostics.
* The **DHT module** plays two parts for every key: the **data owner** part for the entries
  this node created ([Section 5.1](#51-data-owner-state)), and the **holder** part for the entries
  this node stores for the DHT ([Section 5.2](#52-holder-state)).
  It keeps a view of the overlay, built from kirad's notifications ([Section 5.3](#53-overlay-view)).
* **kirad** maintains the overlay. It does not know about entries.
  DHT messages travel as UDP datagrams to the NodeIPs of other nodes, forwarded by KIRA's fast
  forwarding tier. Routing towards a key is done hop by hop by the DHT modules
  ([Section 9](#9-routing-of-requests)), each using its own overlay view.

# 4. Data Model

## 4.1 Entry Types

* **Single**: one opaque byte string. The selector is not used.
* **Array**: byte strings addressed by an index (`u32`). Sparse: indices may be empty.
  All elements form one unit: they share one owner, revision and lifetime.
* **Dictionary**: byte strings addressed by a string identifier.
  Every pair is a unit: pairs of one dictionary may have different owners.

A **selector** addresses an element: none for Single entries, an index for Arrays, an identifier
for Dictionaries.

## 4.2 Units

Every unit carries:

| Field | On the wire | Meaning |
|---|---|---|
| Token | yes | Ownership credential of the data owner ([ADR-0001](adr/0001-owner-generated-token.md), [ADR-0005](adr/0005-keyed-shake256-tokens.md)). |
| Revision | yes | `u64`, set by the data owner, increased by every update. Never wraps. |
| Existence | yes | `false` marks a **tombstone**: the value is gone, token and revision stay until the unit expires. |
| Value | yes | Bytes, or the elements of an Array; absent in a tombstone and in a digest. |
| Remaining lifetime | yes | Time until the unit expires. Times travel as durations, never as clock values ([ADR-0003](adr/0003-relative-time-on-wire.md)). |
| Deadline | no | Local time when the unit expires: the receiving node's time plus the remaining lifetime. |
| Last sync | no | Local time of the last sync of the unit's current revision sent or received; suppresses re-replication ([Section 12.4](#124-re-replication)). A sent sync that requested an acknowledgement counts only once it is acknowledged. |

An entry ceases to exist when its last unit expires.

# 5. State

This section names the state the protocol keeps. All other sections describe how it changes.

## 5.1 Data Owner State

Per key this node owns, the data owner part keeps:

* **Last revision**: the revision of its last accepted update. Unknown after a restart; then it is
  learned from the root before the first update ([Section 10.2](#102-revisions)).
* **Kept-alive elements**: the elements the application asked to keep alive, with their value,
  requested lifetime and time of the next refresh ([Section 10.4](#104-keep-alive)).
* **Operation queue**: the application's operations on the key, run one after another
  (application guarantee [G6](#64-guarantees)).

The token is not kept: it is derived from a node-local secret and the key whenever needed.

## 5.2 Holder State

Per entry this node holds, the holder part keeps its units ([Section 4.2](#42-units)) and its
**holding state**, one of ROOT, REPLICA, DRAINING and DISLODGED:

```
                  (a) closer contact appears
     +------+ ------------------------------> +---------+
     | ROOT |                                 | REPLICA |
     +------+ <------------------------------ +---------+
      |   ^     (b) no closer contact left      |    ^
  (c) |   | (d) root again                  (c) |    | (d) replica again
      v   |                                     v    |
     +-----------------------------------------------+
     |                    DRAINING                   |
     +-----------------------------------------------+
           | (e) confirmed              ^ (f) values obtained
           v                            |
     +-----------------------------------------------+   (h) collect
     |                   DISLODGED                   | ------------> deleted
     +-----------------------------------------------+
```

(g), from DISLODGED back to ROOT or REPLICA, is not drawn.

The holding state is not stored for ROOT and REPLICA: they are derived from the overlay view
and the key whenever needed. DRAINING and DISLODGED are stored, because they depend on what
other nodes confirmed:

| State | Derived or stored | Condition |
|---|---|---|
| ROOT | derived | No valid contact is closer to the key. |
| REPLICA | derived | Not ROOT; the closest contact to the key is in the node's neighborhood, and at most *k* contacts are closer to the key than the node ([Section 5.4](#54-replica-decision)). |
| DRAINING | stored, with its target | Neither ROOT nor REPLICA; the handover is not confirmed yet. |
| DISLODGED | stored | Neither ROOT nor REPLICA; the closest contact confirmed that it holds the entry. |

The holding state is a state of the entry, not of its units: all units of an entry share it.

**Invariant H1.** After every event a node handles, every entry it holds is ROOT, REPLICA, DRAINING
or DISLODGED. In particular, an entry that is neither ROOT nor REPLICA is DRAINING unless a closer
node confirmed it. A node MUST re-establish H1 after every event: a received message, a contact
notification, an application call and a timer.

**Invariant H2.** An entry becomes DISLODGED only from DRAINING, by a confirmation
([Section 13.2](#132-confirmation)), whatever its state was before.

Transitions, by trigger ([Section 13](#13-draining-and-handover) gives the details):

| | From | To | Trigger | Kind |
|---|---|---|---|---|
| | — | ROOT or REPLICA | The node obtains the entry while being root or replica of its key. | reactive |
| | — | DRAINING | The node obtains the entry while being neither root nor replica. | reactive |
| (a) | ROOT | REPLICA | A contact appears that is closer to the key, and the node is a replica. The node seeds the contact ([Section 12.2](#122-seeding)). | reactive |
| (b) | REPLICA | ROOT | No valid contact is closer to the key anymore. | reactive |
| (c) | ROOT or REPLICA | DRAINING | The node is neither root nor replica anymore. | reactive |
| (d) | DRAINING | ROOT or REPLICA | The node is root or a replica again. | reactive |
| (e) | DRAINING | DISLODGED | The target confirms ([Section 13.2](#132-confirmation)). | reactive |
| (f) | DISLODGED | DRAINING | The node obtains values of the entry: they may be newer than what was confirmed. | reactive |
| (g) | DISLODGED | ROOT or REPLICA | The node is root or a replica again before the collect. | reactive |
| (h) | DISLODGED | — | The next collect deletes the entry. | periodic |
| | any | — | The last unit expires. | periodic |

A node enters DRAINING only when it is neither root nor replica: only then would it delete the entry.
A root that learns of a closer node seeds it and stays a replica of the key, so it keeps the entry.
If the seeding fails, nothing is lost: re-replication gives the entry to the new root
([Section 12.2](#122-seeding)).

## 5.3 Overlay View

The DHT module keeps a copy of the overlay as far as it needs it: its own node and its valid
contacts with their NodeIDs and addresses, built from kirad's notifications
([Section 7](#7-kira-interface)). All roles of [Section 5.2](#52-holder-state) are decided on this view;
views of different nodes may differ while the overlay changes.

Without a connection to kirad, the view is empty: the node is root of every key for its own
operations, and takes part in no replication.

The view also yields the **churn level** ([Section 12.6](#126-churn-delay)).

## 5.4 Replica Decision

No message tells a node that it is a replica: it decides on its own overlay view. The decision has
to agree with the root, which replicates to its *k* closest contacts to the key
([Section 11](#11-replication-by-the-root)): a node that receives an entry without considering
itself a replica hands it over and deletes it ([Section 13](#13-draining-and-handover)), so a wrong
decision costs a copy. A node is a replica of a key if it is the root, or if both hold:

1. **Neighborhood:** the closest contact to the key is among its `bucket_size` closest contacts:
   `closest(key, 1) ∈ closest(own NodeID, bucket_size)`.
2. **Rank:** at most *k* of its valid contacts are closer to the key than itself.

Neither condition suffices alone, as each makes up for what the other can't tell.

**Why the rank.** It is the root's own criterion, seen from the other side: exactly the *k* closest
nodes to the key besides the root have at most *k* nodes closer to it, the root included. The
neighborhood doesn't tell this: that the root is close to a node doesn't mean that the node is among
the closest ones to the key. Without the rank, nodes near the key that no root replicates to would
keep entries as well, and answer `Fetch`es from copies that nothing but re-replication updates.

**Why the neighborhood.** The rank counts the contacts a node *knows*, so it is reliable only where
the node knows all nodes, or at least more than *k* closer ones. kirad splits only the bucket that
covers a node's own NodeID. All nodes of a distant part of the ID space share one bucket. A full one
suffices to tell, but it holds fewer than `bucket_size` contacts while the node hasn't discovered them. A distant node
that knows at most *k* nodes there would count itself among the closest ones, however many there
are: the less it knows, the more often it would claim to be a replica, and keep and serve entries
instead of handing them over. Close to its own NodeID, buckets split and kirad knows the nodes well.
So a node only counts there and is no replica of any other key.

**Why `bucket_size` contacts.** The neighborhood has to be larger than *k*. Distances are symmetric,
but being among the closest contacts isn't: with *k* = 10, let 6 nodes including the root share the
key's side of a split of the ID space, and 15 nodes be on the other side. The root replicates to 5
of those 15, each of which has 14 contacts closer to itself than the root. A neighborhood of *k*
contacts excludes the root there, and only 6 of the 11 copies remain. It must not be much larger
than what a node knows well either, as then the rank misleads again: `bucket_size` is what the
bucket of the node's own NodeID holds.

In simulated networks of 20 to 2000 nodes with random NodeIDs, `bucket_size` 20 and *k* = 10, the
nodes keep 11 copies of almost every entry; the neighborhood alone, with *k* contacts, keeps 9.4 on
average and for some entries only the root's. If a node knows its 20 closest nodes but only 3 nodes
per distant bucket, the rank alone makes up to about 160 distant nodes per key claim to be replicas, both
conditions together none.

Limits:

* A node that doesn't know its neighborhood yet, e.g. at start-up, may consider itself a replica
  wrongly. It stops as soon as it knows more than *k* closer contacts, and drains its entries.
* If more than `bucket_size` nodes are on the other side of a split and few on the root's, a
  replica may still be excluded ([Section 20](#20-open-issues)).
* `bucket_size` is kirad's (K1 of [Section 7](#7-kira-interface)): a larger one would extend the
  neighborhood to nodes that kirad doesn't know.

# 6. Application Interface

The DHT module MUST offer the operations below to local applications over the [Varlink] interface
`edu.kit.tm.telematics.kira.dht`. It MAY offer them to remote applications.

## 6.1 Operations

| Operation | Arguments | Result |
|---|---|---|
| `put` | key, type, selector (Array and Dictionary only), value, requested lifetime (optional), keep alive (optional) | Granted lifetime. |
| `get` | key, type (optional), selector (optional) | Value(s), each with its remaining lifetime. |
| `stat` | key, type (optional), selector (optional) | Type, existence, remaining lifetime, whether the caller owns it; with a selector, the same for the selected element only. Never the revision or the token. |
| `delete` | key, type, selector (optional), requested lifetime (optional), keep alive (optional) | Remaining lifetime of the tombstone. |
| `dump` | — | The entries held locally, with their holding state and elements, for diagnostics. |

Without a selector, `get` returns all elements of an Array or Dictionary, and `delete` deletes all
elements of the caller. With a selector, `stat` describes the selected element only: `NotFound` if
there is none.

A `delete` of an element that doesn't exist creates its tombstone: the element stays deleted, and
reserved for the caller, until the tombstone expires ([Section 10.1](#101-acceptance-at-the-root)).
With **keep alive**, the tombstone is refreshed like a kept-alive value.

A `put` MUST give a selector for an Array or Dictionary and MUST NOT give one for a Single; no
operation takes a selector for a Single. Otherwise the module answers `InvalidArgument`.

A selector of the wrong kind, an identifier for an Array or an index for a Dictionary, MAY be
translated: an index to the identifier of its decimal string, an identifier to
the index it parses to as a decimal `u32` in canonical form (no sign, no leading zeros), so that both
directions are inverse. A module that translates answers `InvalidArgument` if the translation fails;
a module that doesn't translate answers `Unsupported`.

## 6.2 Lifetimes

A `put` without a requested lifetime requests `default_lifetime` ([Section 18](#18-parameters)).
The root grants `min(requested, max_lifetime)`; the application MUST treat the granted lifetime as
authoritative. With **keep alive**, the module refreshes the elements, values or tombstones, before
they expire ([Section 10.4](#104-keep-alive)).

## 6.3 Errors

| Error | Meaning |
|---|---|
| `NotFound` | No live entry or element under the key. |
| `PermissionDenied` | The caller is not the data owner. |
| `Conflict` | A newer revision exists, or the revision is exhausted. |
| `Unsupported` | The operation doesn't fit the entry type, or the selector is of the wrong kind and the module doesn't translate it ([Section 6.1](#61-operations)). |
| `TooLarge` | Key, value or entry exceed a node limit. |
| `InvalidArgument` | Malformed key, selector or lifetime; a selector missing or given contrary to [Section 6.1](#61-operations); or a selector of the wrong kind that fails to translate. |
| `Timeout` | No answer in time. |

The errors of the protocol ([Section 8](#8-messages)) map to them: `Token` to `PermissionDenied`,
`Outdated` to `Conflict`, `Invalid` to `InvalidArgument`, `HopLimit` to `Timeout`, and the others to
the error of the same name.

## 6.4 Guarantees

* **G1 Ownership.** Only the data owner can update or delete a unit until it expires.
* **G2 Lifetime.** A unit lives at most for the granted lifetime of the most recent update or
  refresh. Reads MUST NOT extend it.
* **G3 Keep alive.** A kept-alive element is refreshed before it expires. If the root rejects a
  refresh permanently (`Conflict`, `PermissionDenied`), refreshing stops.
* **G4 Eventual consistency.** A `get` after a successful `put` eventually returns that value or a
  newer one ([Section 17](#17-convergence)).
* **G5 Deletion.** After `delete`, `get` eventually returns `NotFound`. Other nodes cannot create
  the deleted element until it would have expired.
* **G6 Ordering.** Operations of one node on one key take effect in call order.

# 7. KIRA Interface

The DHT module needs from kirad:

* **K1 Own node.** Its NodeID and NodeIP, whether its fast forwarding tier supports key-based
  routing ([Section 9](#9-routing-of-requests)), with the prefix of the KeyIPs, and the bucket size
  of its routing table ([Section 5.4](#54-replica-decision)).
* **K2 Contact notifications.** A notification whenever a contact becomes valid, becomes invalid,
  is removed or is replaced; on connecting, one for every valid contact.
* **K3 Delivery.** Datagrams to the NodeIP of a contact are delivered along the overlay path, by the
  fast forwarding tier.
* **K4 Key-based delivery** (optional, as reported by K1). A datagram to the KeyIP of an identifier,
  its prefix followed by the identifier, is delivered by the fast forwarding tier to the node whose
  NodeID is closest to the identifier, as far as kirad knows.

The DHT module derives `closest`, roots and replicas from its overlay view
([Section 5.3](#53-overlay-view)) and does not ask kirad per message.
`closest(id, n)` MUST order contacts strictly by XOR distance, like the `closest` function of kirad.

# 8. Messages

Every message is one UDP datagram to the DHT port of a node's NodeIP, or for a `Publish`, of the
KeyIP of its key ID ([Section 9](#9-routing-of-requests)). It carries a protocol version
and a nonce; a response echoes the nonce of its request and goes straight to the address of the
request's origin. Messages of other versions are dropped. The encoding is defined separately.

| Message | Direction | Routing | Answered by |
|---|---|---|---|
| `Publish` (Write, Delete, Refresh) | data owner → root | key-based, by KeyIP or hop by hop | `Published` or `Error` |
| `Fetch` (Values, Stat) | requester → first holder or root | key-based, hop by hop | `Values`, `Stat` or `Error` |
| `Replicate` | root → replicas | direct | — |
| `Sync` | holder → holder | direct | `SyncAck` if requested, else — |
| `Pull` | receiver of a `Sync` → its sender | direct | `Pulled` or `Error` |

Fields:

* **Common to requests:** the origin (NodeID and address), the key ID.
* **`Publish`, `Replicate`:** DHT hops so far, type, selector, revision, lifetime (requested in a
  `Publish`, granted in a `Replicate`), token, and the mode: `Write` with the value, `Delete`, or `Refresh`.
  A `Replicate` is a `Publish` the root accepted, with the root as origin.
* **`Published`:** whether the addressed element was created, and the granted lifetime.
* **`Fetch`:** DHT hops so far, expected type (optional), selector (optional), and the mode:
  `Values`, or `Stat` with a fingerprint of the requester's token, to tell whether it owns the entry.
* **`Values`:** type, and the selected elements with selector, remaining lifetime and value.
* **`Stat`:** type, existence, highest revision, highest remaining lifetime, whether the requester
  owns it, and the metadata of a selected pair.
* **`Sync`:** type, whether an acknowledgement is requested, and units: per unit its pair identifier
  (Dictionary), revision, existence, remaining lifetime, token and, unless it's a digest, its value.
* **`Pull`:** the units needed: pair identifiers, or the whole entry.
* **`Pulled`:** type and the needed units with their values, as many as fit into one datagram.
* **`Error`:** `Unsupported`, `Token`, `Outdated` (with the stored revision), `NotFound`, `TooLarge`,
  `Invalid`, `HopLimit`.

A `Sync` whose units don't fit into one datagram is split into several; each acknowledged one is
sent after the previous one was acknowledged.

Whether a `Replicate` or `Sync` is applied as authoritative is decided by the receiver
([Section 14](#14-merging)); no message carries such a flag.

# 9. Routing of Requests

`Publish` and `Fetch` are routed by key: every DHT module that receives one decides on its own
overlay view whether it is the root, and otherwise forwards it towards the root. Its **next hop** is
the valid contact closest to the key if it is closer than the module itself; a module without a next
hop is the root and answers. Every forward by a DHT module, including the first one by the origin, is
a **DHT hop**; a request that exceeds `max_hops` DHT hops is answered with `HopLimit`.
Responses go straight to the origin.

The origin sends

* a `Publish` to the KeyIP of the key ID if its fast forwarding tier supports key-based routing
  (K1, K4), and to the NodeIP of its next hop otherwise;
* a `Fetch` to the NodeIP of its next hop, so that every module on the way can answer it.

Every other module forwards a request to the NodeIP of its next hop.

By key-based routing, a `Publish` reaches the node that kirad considers closest to the key without
passing the DHT modules in between. Its DHT module still decides on its own overlay view: if it
knows a closer contact, e.g. while its view lags behind kirad, it forwards the `Publish` to that
contact's NodeIP, as kirad would deliver the KeyIP to itself again.
A module whose node supports key-based routing MUST receive datagrams to the KeyIPs delivered to its
node. A datagram to a KeyIP is dropped by nodes without key-based routing on its path, so a module
SHOULD use key-based routing only if all nodes of the KIRA domain support it; a lost `Publish` is
handled like any lost datagram, by the timeout and retry of the origin.

**Per-hop lookup.** Every module on the way answers a `Fetch` if it is ROOT or REPLICA of the key and
holds a live entry for it, with the selected element if the `Fetch` has a selector; otherwise it
forwards the `Fetch`. A DRAINING or DISLODGED entry is not used: it is not kept up to date.
The root answers `NotFound` if it holds no live entry. A `Fetch` MUST NOT be answered from a unit
past its deadline, and MUST NOT extend any lifetime.

A `Publish` is only answered by the root.

`Replicate`, `Sync` and `Pull` go directly to a contact's address.

**Retries.** A request without a response is sent again under a new nonce right away, waiting twice
as long as the attempt before: attempt *i* (from 0) waits `first_wait × 2^i`, jittered by ±50 %,
and the request fails after `retries` retries. A repeated `Sync` carries the lifetimes remaining when
it is repeated: those of the first attempt would extend them by the waits (G2). Requests are retried by one of two policies, as they
travel differently:

* **Key-routed** (`key_routed_retry`): `Publish` and `Fetch` of the origin, refreshes included. They
  don't cascade, so they go out at once and are never held back by the churn delay.
* **Direct** (`direct_retry`): acknowledged `Sync`s and `Pull`s between holders. Reactive messages
  that contact changes trigger and that start a chain of syncs, the `Sync`s of seeding, forwarding
  and the first handover, are held back by the churn delay before their first send
  ([Section 12.6](#126-churn-delay)); their retries are not.

Responses are never delayed and never retried: nothing acknowledges them. One-way `Sync`s and
`Replicate` are not retried.

# 10. Publication

## 10.1 Acceptance at the Root

The root applies a `Publish` to the addressed unit. It first rejects a malformed `Publish`, a selector
that doesn't fit the type or a write without an element, with `Invalid` or `Unsupported`, and a value
over `max_value_size` with `TooLarge`. Then it checks in this order and rejects at the first failure:

1. The entry exists and its type differs: `Unsupported`.
2. The unit exists and the token differs: `Token`.
3. The revision is outdated: `Outdated`, carrying the stored revision. Outdated is
   * for a write: a lower revision, or the same revision with another value;
   * for a delete: a lower or the same revision;
   * for a refresh: a lower revision.

A tombstone is a unit like any other; it differs from a value only in its existence. If the unit
doesn't exist, a write creates it and a delete creates a tombstone, both with the deadline from the
granted lifetime; a refresh fails with `NotFound`.

* A **write** sets token, revision, value and the deadline from the granted lifetime.
* A **delete** replaces the value by a tombstone, keeping token and deadline. A delete of an Array
  element removes the element and keeps the unit; the unit becomes a tombstone when its last element
  is removed. A delete of an element of an Array that doesn't exist fails with `NotFound`.
* A **refresh** sets the deadline from the granted lifetime and touches nothing else, also of a
  tombstone. A refresh that selects an element of an Array fails with `NotFound` if the Array
  lacks the element: the data owner writes it again ([Section 10.4](#104-keep-alive)).

The root grants `min(requested, max_lifetime)`.
An accepted write or delete is replicated ([Section 11](#11-replication-by-the-root)).

**Missing base.** A write or delete of an Array element changes the whole Array from the revision
before. The root accepts the revisions of one owner one after another
([Section 10.2](#102-revisions)), so a root that holds an older revision of the owner's Array than the
one before, or none while the revision is above 1, missed revisions: e.g. a new root that wasn't
seeded yet, or a replica that became root after missing a `Replicate`. Applying the element would
create the root's revision without the elements it missed, which its replicas then take as
authoritative. So the root MUST defer the `Publish` instead: it pulls the entry from its *k* closest
contacts to the key, each `Pull` retried 3 times, and applies the `Publish` once it holds the revision
before, or once all pulls are done: then the base is gone, e.g. expired, and the element starts the
Array anew. A repeated `Publish` of the origin replaces the deferred one, and later publications of
the key wait behind it.

## 10.2 Revisions

The data owner keeps the last revision of each key it owns. An update carries the last revision plus
one; a refresh carries the last revision. If it doesn't know the revision, e.g. after a restart, it
MUST learn it with a `Fetch` (Stat) first. If the root answers `Outdated`, the data owner MAY retry
once with the stored revision plus one, a refresh with the stored revision: the data owner missed
the response to an update the root accepted, as the root checks the token first.

Revisions never wrap: a data owner whose last revision is `u64::MAX` answers an update with
`Conflict` without sending it, and recovers by letting the entry expire.

## 10.3 Republishing

A data owner republishes an element by sending a refresh to keep it alive, or by repeating an update.
Republishing is the only way the lifetime of a unit grows. Replicas never extend lifetimes on their
own ([Section 14](#14-merging)).

## 10.4 Keep Alive

For a kept-alive element, value or tombstone, the data owner sends a refresh every
`keepalive_interval` (jittered), and never later than half the granted lifetime. The refresh of a
kept-alive Array element selects the element, so that the root tells whether it lost it; that of a
deleted Array element refreshes the whole Array. If the root answers
`NotFound`, the data owner writes the value, or deletes the element, again. If the root answers `Conflict` or `PermissionDenied`, it stops refreshing (G3).
Other failures are retried after the longest wait of the key-routed policy, jittered by ±50 %.

## 10.5 Without kirad

A node without a connection to kirad is the root of every key for its own operations. When it
connects, the entries it published meanwhile reach the actual roots by seeding and handover
([Section 12.2](#122-seeding), [Section 13](#13-draining-and-handover)).

# 11. Replication by the Root

The root replicates every accepted publication to its *k* closest contacts to the key, taken from its
overlay view ([ADR-0002](adr/0002-root-driven-replication.md)):

* A write or delete is sent as `Replicate`, carrying the granted lifetime. No digest precedes it, and it
  is not answered.
* A refresh is sent as a one-way digest `Sync`: replicas holding the revision take the new lifetime.

The root answers the origin and replicates at once, also while its contacts churn: holding
`Replicate` back would let replicas answer `Fetch`es with the old value meanwhile.

A receiver applies a `Replicate` from an authoritative sender as is, including token and lifetime;
otherwise, e.g. while the overlay views differ, it merges it like a `Sync` with values
([Section 14](#14-merging)): a non-root never extends a lifetime. Two exceptions:

* A `Replicate` of an older revision than the receiver holds of the same owner arrived late, after
  a newer one, and is ignored.
* A `Replicate` of an Array element is the change from the revision before. The receiver applies it
  only to that revision of the owner's Array; on another one it would hold the root's revision with
  other elements, which no digest reveals, as the revisions are equal. Lacking the revision before,
  it pulls the Array from the root instead ([Section 12.1](#121-the-sync-exchange)).

Replication counts as a sync of the entry: it suppresses re-replication ([Section 12.4](#124-re-replication)).

# 12. Synchronization

Synchronization repairs what replication can't reach: nodes that appear, messages that get lost,
and roots that change.

## 12.1 The Sync Exchange

A `Sync` carries units either as a **digest** (metadata without values) or **with values**.

1. The receiver merges the units ([Section 14](#14-merging)).
2. For every unit of a digest it lacks or holds in an older revision, and would take, it sends a
   `Pull` to the sender. A `Pulled` carries as many units as fit into one datagram; the receiver pulls
   the remaining ones again as long as some arrive. A `Pull` is retried by the direct policy
   ([Section 9](#9-routing-of-requests)), and never held back: it answers a `Sync` that already was.
3. If the `Sync` requested an acknowledgement, the receiver answers `SyncAck` **once it holds all
   units of the `Sync` it takes** by the merge rules: right after merging, or after its pulls completed.
   Units it doesn't take count as settled: another owner's unit from a sender that isn't authoritative,
   a value over its size limit, or an expired unit. If a pull fails, it sends no acknowledgement;
   the sender retries. A `Pulled` without any of the needed units, or `NotFound`, is a failed pull.
4. A receiver that obtained values of an acknowledged `Sync`, with values or by pulling, forwards
   them ([Section 12.3](#123-forwarding)).
5. A receiver of a one-way `Sync` from a sender that isn't authoritative, carrying units of the same
   owner in older revisions than the receiver holds, sends a one-way digest `Sync` of its units back:
   the sender pulls them. This repairs holders that no replication reaches, e.g. a replica by its
   own view that isn't among the root's *k* closest contacts ([Section 5.4](#54-replica-decision)).

A receiver that already holds every unit in that revision pulls nothing and forwards nothing,
which ends every chain of syncs.

A `SyncAck` therefore means: the receiver holds the units in at least the revision of the `Sync`,
or holds a state that prevails over them, as the receiver is closer to the root than the sender.
This is what seeding and handover rely on ([Section 13](#13-draining-and-handover)).

## 12.2 Seeding

*Reactive: a contact C appears.*

For every entry this node was ROOT of before C appeared, if C is among its *k* closest contacts to the
key, the node sends C a `Sync` **with values**, requesting an acknowledgement: C is expected to lack
the entry. The seeding waits for the churn delay ([Section 12.6](#126-churn-delay)); then each `Sync` is
retried by the direct policy ([Section 9](#9-routing-of-requests)) until it is acknowledged, e.g. as
C's DHT module may not be up yet.

If C is closer to the key than the node, C is the new root, and the node seeds it like any other
contact. The node stays a replica, or starts DRAINING if it is no replica anymore
([Section 13](#13-draining-and-handover)). A replica keeps the entry, so nothing is lost if all
retries fail: re-replication gives the entry to C. Failed attempts don't suppress it
([Section 4.2](#42-units)).

Nodes that were not ROOT MUST NOT push entries to appearing contacts: the root's seeding suffices, and
re-replication repairs the rest.

## 12.3 Forwarding

*Reactive: this node obtained values of an entry by an acknowledged `Sync`.*

The sender of an entry need not know the root. E.g. a node that published an entry while isolated
seeds it at a new contact C, taking it for the root; C learned about the root before it held the
entry, so no contact appears that would make C seed the root, and re-replication of C stays
suppressed by the syncs of the sender.

An acknowledged `Sync`, a seeding, handover or forward, is what a node sends when it takes the
receiver for the root. So a node that obtained values of an entry by an acknowledged `Sync`, with
values or by pulling after a digest:

* if it is a REPLICA and knows a contact closer to the key than itself, MUST send an acknowledged
  digest `Sync` of these units to its closest contact to the key, unless that contact is a node it
  got the values from; the receiver forwards in turn what it obtains, so the values pass from contact
  to contact towards the root, like a handover that keeps the entry;
* if it is the ROOT, MUST send a one-way digest `Sync` of these units to its other *k* closest
  contacts to the key, except the nodes it got the values from, like the replication of a refresh
  ([Section 11](#11-replication-by-the-root));
* if it is no replica, drains the entry instead ([Section 13](#13-draining-and-handover)).

Values obtained by a one-way `Sync`, a `Replicate` or a `Pulled` answering a one-way digest are not
forwarded: their senders know the root's replicas, and re-replication repairs what they miss. This
keeps a forward to one message per hop instead of a fan-out at every receiver.

The node forwards after a delay of 3 s, jittered by ±50 %, plus the churn delay; units of the entry
obtained meanwhile are forwarded with them. The forward is retried by the direct policy
([Section 9](#9-routing-of-requests)).

## 12.4 Re-replication

*Periodic: several rounds per `restore_interval`, jittered by ±50 %.*

Every REPLICA sends a one-way digest `Sync` of each entry to its *k* closest contacts to the key, so
that every entry is synced at least once per `restore_interval`: the rounds run more often than that,
e.g. twice per interval. A replica SHOULD skip an entry if it sent or received a sync with the entry's
current revision within the last `restore_interval`: then usually only one replica syncs an entry per
interval, instead of all of them.
DRAINING entries are synced to the closest contact only, regardless of suppression
([Section 13.3](#133-fallback)). Re-replication is periodic: its `Sync`s are never held back by the
churn delay. DISLODGED entries are not synced: a node that is no replica
doesn't know the replicas well.

## 12.5 Handover

A sync that ends a draining; see [Section 13](#13-draining-and-handover).

## 12.6 Churn Delay

While the closest contacts of a node change a lot, e.g. during network start-up, syncs triggered by
contact changes would chase short-lived contacts and cascade through the network. So a node measures
its **neighborhood churn**: every notification that changes the valid contacts among
`closest(own NodeID, 2 × bucket_size)`, its innermost 2 buckets, adds 1 to a level that decays
continuously with the time constant `neighborhood_churn_time_constant` (τ). At any time, the level is
`Σ e^(−age/τ)` over the past changes, so it rises with every change and almost vanishes 4τ after the
last one. As decay composes (`e^(−a/τ) · e^(−b/τ) = e^(−(a+b)/τ)`), a node brings the level up to
date only when it counts a change or reads it; a level below 0.01 counts as 0.

The **neighborhood churn signal** is `min(1, level / max(10, 2k))`, from 0 to 1: a replaced replica
takes two changes, one out and one in, so 2*k* changes replace about all replicas of a key close to the
node. At least 10 changes saturate it, so that a single change, e.g. a join, costs at most a tenth of
the churn delay with a small redundancy.

The **churn delay** is the signal times `max_churn_delay`. It holds back the first send of the
reactive direct messages that contact changes trigger and that can cascade through the network
while it converges: the `Sync`s of seeding, forwarding and the first handover of a draining entry.
It doesn't lengthen their retries. Periodic tasks, re-replication and fallback, are not delayed, nor
are the root's replication ([Section 11](#11-replication-by-the-root)), `Pull`s, responses and
key-routed requests ([Section 9](#9-routing-of-requests)).

# 13. Draining and Handover

A node may hold the only copy of an entry: a root that was just displaced by closer nodes before its
`Replicate` arrived, or a node that received an entry from a node that didn't know the root. So a node
MUST NOT drop an entry it is neither root nor replica of before the closest contact confirmed that it
holds the entry. Until then the entry is DRAINING. A root or replica drops an entry only by expiry.

## 13.1 Starting

An entry starts DRAINING as soon as the node holds an entry it is neither ROOT nor REPLICA of, whatever
its state was before: because its contacts changed, e.g. closer nodes appeared, or because it received
the entry, e.g. from a node that took it for the root ([Section 12.3](#123-forwarding)).

The **handover**: the node sends an acknowledged `Sync` after the delay of a forward
([Section 12.3](#123-forwarding)) to its target, the closest contact to the key when the `Sync` is
sent, retried by the direct policy ([Section 9](#9-routing-of-requests)). The `Sync` is a digest, or carries the values if the node was ROOT right before: then the
target likely lacks the entry.

## 13.2 Confirmation

A draining ends with confirmation when the node receives a `SyncAck` for the last `Sync` of the entry
it sent to the target. Only the target confirms a draining, or the closest contact of a fallback round
([Section 13.3](#133-fallback)): an acknowledgement of an earlier target that arrives late does not
confirm a newer draining.

Values of the entry obtained after the last handover or fallback `Sync` was sent restart the
handover: only the acknowledgement of a `Sync` sent after them confirms.

On confirmation, the entry is DISLODGED.

## 13.3 Fallback

With every re-replication round, a node sends a digest `Sync` of each DRAINING entry to its then
closest contact to the key, asking it to acknowledge, regardless of suppression, retried by the direct
policy without the churn delay. It sends to that contact only: the node is no replica and doesn't
know the replicas well.

The closest contact acknowledges once it holds the entry, after pulling the values it lacks
([Section 12.1](#121-the-sync-exchange)). That acknowledgement confirms the draining.

Two cases arise at the closest contact:

1. It holds the revision already, e.g. from another replica: it acknowledges right away.
2. It lacks units: it pulls them, and acknowledges once it holds them.

## 13.4 Ending without Confirmation

* **Root or replica again.** If the node is ROOT or REPLICA of the key again, it stops draining.
  This covers a target that disappears.
* **Expiry.** The draining ends when the entry expires.

## 13.5 Termination

Every draining ends: as long as the node is neither ROOT, REPLICA nor confirmed, each re-replication
round sends an acknowledged sync to the then closest contact. kirad invalidates unreachable contacts,
so an unreachable target drops out of the closest contacts; if none is left that is closer, the node
is ROOT again. And at the latest, the entry expires.

# 14. Merging

A node merges the units it receives by `Replicate`, `Sync` or `Pulled` unit by unit, by these rules:

* **From an authoritative sender** (the root, from the receiver's view): the receiver takes the unit as
  is, including token, revision, existence and remaining lifetime, also if the token or the type differs.
  This lets a root's state prevail, e.g. after two KIRA networks merged.
* **From any other sender:**
  * a unit of another owner (another token) is ignored;
  * a unit of the same owner with a higher revision replaces the stored one;
  * a unit with the stored revision can only shorten the deadline, never extend it;
  * an entry of another type is ignored.
* A unit without remaining lifetime is ignored, and so is a value exceeding the node's size limit.
* A digest unit that the receiver would take is pulled ([Section 12.1](#121-the-sync-exchange)).
* Single and Array entries are one unit each and are never merged element by element:
  the highest revision wins. Dictionaries merge pair by pair.

A node records the time of the merge as the last sync of every unit it took or that had the same
revision; this suppresses its re-replication ([Section 12.4](#124-re-replication)).

# 15. Expiry and Dislodgement

*Periodic: every `collect_interval`, jittered by 0.5–1.5×.*

* **Expiry.** Every node deletes units past their deadline, including tombstones. An entry without
  units is deleted with its holding state.
* **Dislodgement.** Every node deletes its DISLODGED entries. Deletion runs with the collect, not on
  every contact notification, so that entries don't flap with contacts that come and go:
  an entry that is a replica again before the collect stays.

A DISLODGED entry MUST NOT be used to answer a `Fetch` and is not synced: nothing keeps it up to date.

# 16. Tasks

Reactive tasks run when their event is handled; periodic tasks run on jittered timers.
Delayed reactive tasks wait for a timer, but are triggered by an event.

| Task | Kind | Trigger | Runs at | Section |
|---|---|---|---|---|
| Answer or forward `Publish` / `Fetch` | reactive | message | every hop | [9](#9-routing-of-requests), [10.1](#101-acceptance-at-the-root) |
| Pull the base of a deferred `Publish` | reactive | element of an Array without the revision before | root | [10.1](#101-acceptance-at-the-root) |
| Replication | reactive | accepted publication | root | [11](#11-replication-by-the-root) |
| Merge, pull, acknowledge | reactive | `Replicate`, `Sync`, `Pulled` | any holder | [12.1](#121-the-sync-exchange), [14](#14-merging) |
| Seeding | reactive, delayed by churn | contact appears | root | [12.2](#122-seeding) |
| Forwarding | reactive, delayed 3 s + churn | values obtained by an acknowledged `Sync` | replica that knows a closer node, root | [12.3](#123-forwarding) |
| Start draining, handover | reactive, sync delayed 3 s + churn | any event leaving an entry neither ROOT nor REPLICA | any holder | [13.1](#131-starting) |
| Confirm, end draining | reactive | `SyncAck`, contact change | draining holder | [13.2](#132-confirmation), [13.4](#134-ending-without-confirmation) |
| Retry `Publish` / `Fetch` | reactive, key-routed backoff | missing response | data owner | [9](#9-routing-of-requests) |
| Retry acknowledged `Sync` / `Pull` | reactive, direct backoff | missing `SyncAck` / `Pulled` | any holder | [9](#9-routing-of-requests), [12.1](#121-the-sync-exchange) |
| Publish of the application | reactive | application call | data owner | [10](#10-publication) |
| Refresh | periodic, `keepalive_interval` | timer | data owner | [10.4](#104-keep-alive) |
| Re-replication, fallback | periodic, `restore_interval` | timer | replica, draining holder | [12.4](#124-re-replication), [13.3](#133-fallback) |
| Expiry, dislodgement | periodic, `collect_interval` | timer | any holder | [15](#15-expiry-and-dislodgement) |

Periodic timers MUST be jittered to avoid synchronized traffic among nodes.

# 17. Convergence

## 17.1 The State is a CRDT

The replicated state of a unit is `(token, revision, existence, value, deadline)`. Between holders that
are not authoritative for each other, merging ([Section 14](#14-merging)) is

* commutative and associative: the result depends only on the highest revision per owner, and on the
  earliest deadline within it;
* idempotent: merging a state again changes nothing.

So the units form a state-based CRDT: a last-writer-wins register per unit, ordered by revision, with
the deadline as a second component that only shrinks; a Dictionary is a map of such registers.
Holders that exchange their states in any order, any number of times, end up with the same state.

Two properties make the order of revisions meaningful:

* **Single writer per unit.** Only the root accepts updates, and only from the owner of the token,
  with increasing revisions ([Section 10.1](#101-acceptance-at-the-root)): there are no concurrent
  writes of one revision.
* **Root authority.** The root's state overrides any other ([Section 14](#14-merging)), which settles
  conflicts the CRDT can't: two owners of one key after networks merged, and lifetimes, which only the
  root extends (G2).

## 17.2 Every Replica Reaches the Root's State

Assume the overlay stops changing, so all nodes agree on the root and replicas of a key.

1. The root holds every accepted update: it accepted it ([Section 10.1](#101-acceptance-at-the-root)).
2. Replication gives it to every replica. A lost `Replicate` is repaired by the next re-replication round of any
   replica holding the update, within `restore_interval`, or by the root's.
3. A replica that lacks an update learns of it from a digest and pulls it. A pull that fails is
   repeated in the next round.
4. Every replica merges towards the highest revision, which is the root's ([Section 17.1](#171-the-state-is-a-crdt)).

So within a bounded number of re-replication rounds after the overlay settled, every replica holds the
root's state.

## 17.3 No Entry is Lost while the Overlay Changes

While the overlay changes, the root of a key moves. An entry is not lost as long as some node holds it:

* A root that learns of a closer node seeds it and keeps the entry as long as it is a replica
  ([Section 12.2](#122-seeding)); re-replication repairs a failed seeding (12.4).
* A node that is no replica keeps the entry until the closest node it knows confirmed (13.2);
  the confirmation means that node holds it (12.1).
  That node is closer to the key; repeating this, the entry moves towards the root.
* A node that received an entry and knows a closer node forwards it ([Section 12.3](#123-forwarding)), so
  an entry also reaches a root that its sender didn't know.
* Every draining ends (13.5), and DISLODGED requires a confirmation (H2): no node deletes the
  last copy it knows of, except by expiry.

## 17.4 Lifetimes Converge

Only the root extends lifetimes, by publications of the data owner; everyone else only shortens them
towards the root's. So when the data owner stops republishing, every copy expires no later than the
root's granted lifetime allows, and deleted elements disappear everywhere (G5).

## 17.5 Limits

The DHT is eventually consistent (G4). While the root of a key moves, a `Fetch` routed to the new
root may get `NotFound` until the seeding, a forward or a re-replication reached it; the churn delay lengthens this
window on purpose, while contacts are short-lived. Messages are not authenticated beyond the token
([Section 19](#19-security-considerations)).

# 18. Parameters

Parameters MAY differ between nodes.

| Parameter | Default | Meaning |
|---|---|---|
| `bucket_size` | kirad's | Bucket size of kirad's routing table, reported by kirad (K1 of [Section 7](#7-kira-interface)); the size of the neighborhood ([Section 5.4](#54-replica-decision)). Not configurable. |
| *k* (`redundancy`) | `max(3, bucket_size / 2)` | Replicas per entry, excluding the root. |
| `default_lifetime` | 4 h | Lifetime of a put that requests none. |
| `max_lifetime` | 7 d | Largest lifetime the root grants. |
| `keepalive_interval` | 1 h | Interval of refreshes of kept-alive elements. |
| `restore_interval` | 5 min | Interval of re-replication and of its suppression. |
| `collect_interval` | 1 min | Interval of expiry and dislodgement. |
| `key_routed_retry` | 0.5 s, 5 retries | First wait and retries of `Publish` and `Fetch` of the origin. |
| `direct_retry` | 0.5 s, 5 retries | First wait and retries of acknowledged `Sync`s and `Pull`s. |
| `max_hops` | — | DHT hops of a key-based request before `HopLimit`. |
| `max_value_size` | below 64 KiB | Largest value; every message fits into one datagram. |
| `neighborhood_churn_time_constant` | 2 s | Time constant τ of the decay of the neighborhood churn. |
| `max_churn_delay` | 4 s | Churn delay at full neighborhood churn. |

Fixed by this protocol: the forward delay of 3 s.

# 19. Security Considerations

KIRA is a trusted domain: nodes are assumed to follow the protocol. The token protects against
accidental overwrites by other applications and nodes, not against malicious nodes: any node on
the path sees it. A malicious node could claim to be the root, drop entries, or forge
acknowledgements. A `Stat` never reveals the token, only whether the requester owns the entry.

# 20. Open Issues

* How a rejected refresh is reported to the application (G3).
* Whether a node answers `Publish` and `Fetch` of others while it is not connected to kirad.
* Caching at the penultimate hop of a `Fetch`, with a lifetime inversely proportional to the
  distance to the root.
* Publish and subscribe to keys.
* Key-based routing of `Fetch` by KeyIP: it skips the per-hop lookup and the caching above.
* A root can still have replicas that don't consider themselves such: if few nodes are on its side
  of a split of the ID space and more than `bucket_size` on the other, the root is beyond the
  neighborhood of its replicas there ([Section 5.4](#54-replica-decision)). A larger neighborhood
  avoids that, but only if nodes know it well.

# Appendix A. Correspondence to the Requirements Draft

| Draft | Here |
|---|---|
| Roles (Root, Replica, Draining, Dislodged) | [5.2](#52-holder-state) |
| APP-DM-1..5, APP-OP-1..10 | [4](#4-data-model), [6](#6-application-interface) |
| APP-1..6 | G1..G6 in [6.4](#64-guarantees) |
| APP-7, APP-8 | `dump`, [6](#6-application-interface) |
| DHT-STATE-1..9 | [4.2](#42-units); "last restore" is now "last sync" |
| PARAM-1..11 | [18](#18-parameters) |
| DHT-1, DHT-3, DHT-4, DHT-5, DHT-10 | [10.1](#101-acceptance-at-the-root) |
| DHT-2 (authoritative store) | Authoritative sender, [14](#14-merging) |
| DHT-6, DHT-7, DHT-8, DHT-9 | [9](#9-routing-of-requests) |
| DHT-11 (root-driven replication) | [11](#11-replication-by-the-root) |
| DHT-12 (merge) | [14](#14-merging) |
| DHT-13 (proactive restore) | Seeding, [12.2](#122-seeding) |
| DHT-14 (periodic restore) | Re-replication, [12.4](#124-re-replication) |
| DHT-15 (digest restore) | The sync exchange, [12.1](#121-the-sync-exchange) |
| DHT-16, DHT-17 | [15](#15-expiry-and-dislodgement) |
| DHT-18, DHT-19, DHT-20 | [10.2](#102-revisions), [10.4](#104-keep-alive) |
| DHT-21 (isolated node is root) | [5.3](#53-overlay-view), [10.5](#105-without-kirad) |
| DHT-22 (forwarding restore) | Forwarding, [12.3](#123-forwarding) |
| DHT-23 (churn signal) | Churn delay, [12.6](#126-churn-delay) |
| DHT-24 (draining) | [13](#13-draining-and-handover) |
| KIRA-1..5 | [7](#7-kira-interface), [9](#9-routing-of-requests) |
| RPC-1..7 | [8](#8-messages) |
| OFR-1, OFR-2, OFR-4 | [20](#20-open-issues) |

Renamed messages: `Store` is `Publish`, `Stored` is `Published`, `StoreDirect` is `Replicate`,
`Restore` is `Sync` and `Restored` is `SyncAck`. The draining of a transfer is replaced by seeding of
the new root ([Section 12.2](#122-seeding)); DRAINING (dislodge) is DRAINING.

[KIRA I-D]: https://datatracker.ietf.org/doc/draft-bless-rtgwg-kira/
[Kademlia paper]: https://homes.cs.aau.dk/~bnielsen/DSE04/papers/kademlia.pdf
[RFC 6940]: https://datatracker.ietf.org/doc/html/rfc6940
[MADR]: https://adr.github.io/madr/
[Varlink]: https://varlink.org/
