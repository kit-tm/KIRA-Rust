---
title: "Requirements Specification: Distributed Hash Table based on KIRA"
subject: Requirements Specification
author: "Julius Rüberg"
date: "October 2026"
---

# Scope

This document specifies a Distributed Hash Table (DHT) module for KIRA ([KIRA I-D]).
The design is inspired by RELOAD ([RFC 6940]); maintenance follows the [Kademlia paper].
KIRA is a trusted domain; instead of certificates, a token-based ownership check is used.

The keywords MUST, SHOULD and MAY are used as in RFC 2119 / RFC 8174.
Design decisions are recorded as architectural decision records (ADR, [MADR]) in [`adr/`](adr/).

## Interfaces

The specification is split by interface.
Each part targets a different reader and uses a different level of abstraction.
Requirement IDs carry the prefix of their interface.

* `APP`: Application interface. Reader: application developer. Answers: what can I call and rely on?
* `DHT`: Module behaviour. Reader: DHT implementer. Answers: what must the module do internally?
* `KIRA`: KIRA interface. Reader: kirad developer. Answers: what must kirad offer to the module?
* `RPC`: Wire protocol. Reader: protocol implementer. Answers: which messages are sent, where, and how?

```
  Application
      |  APP: put / get / stat / delete / subscribe
  +---v--------------+      RPC: Store/Fetch/Stat/...        +--------------+
  |   DHT module     |<--------(fast forwarding tier)------->|  DHT module  |
  +---^--------------+                                       +--------------+
      |  KIRA: closest / next_hop / contact events
  +---v--------------+
  |  kirad           |
  +------------------+
```

## Roles

Roles are always with respect to a key.
A node can hold several roles for the same key.

### Data Owner

The node that created an entry. Only it may modify or delete the entry.

### Requester

A node issuing a get or stat.

### Root Node

The node with no known valid contact closer to the entry's key.
It is authoritative for the entry.

### Replica Node

A node is a replica of a key if the closest node to the key it knows
is one if its *k* closest contacts:
`closest(key, 1) ∈ closest(node, k)`.
The root node is always a replica.

### Draining Node

A node that holds an entry until a closer node confirmed that it holds it
([DHT-24](#dht-24-draining)): a former root that handed it off, which may be a replica as well,
or a node that is no replica of the key anymore.

### Dislodged Node

A node that holds an entry but is no replica of its key ([DHT-17](#dht-17-dislodgement)),
after it drained the entry: the closest node it knows confirmed that it holds the entry.
An entry is dislodged only after draining, whatever the node's role was before.

### Cache Node

A node that cached an entry ([OFR-4](#ofr-4-caching)).

# Application Interface

The application sees a key-value store with ownership.
It does not see tokens, revisions, replicas or the root node.

## Data Model

A key maps to at most one entry. An entry has one of three types.

### APP-DM-1 (Single)

One opaque byte string. The selector is not used.

### APP-DM-2 (Array)

Byte strings addressed by an index (`u32`). The array is sparse: indices may be empty.

### APP-DM-3 (Dictionary)

Byte strings addressed by a key.

### APP-DM-4 (Key)

A key is a string.

### APP-DM-5 (Selector)

Selects an element within an entry:

- Single: No selector
- Arrays: `Index(u32)`
- Dictionaries: `Identifier(string)`

## Operations

### APP-OP-1 (Put)

__Arguments:__ key, type, selector, value, lifetime (incl. special value `KEEP_ALIVE`).
__Result:__ granted lifetime.

* With a new selector adds an element on an array or dictionary.
* Overwrites existing elements.
* Successive puts extend the value's lifetime, keeping it alive.

### APP-OP-2 (Get)

__Arguments:__ key, (_?type?_), selector.
__Result:__ value and remaining lifetime.

* Returns all key-value-pairs on a dictionary without a selector.
* Returns all values on an array without a selector.

### APP-OP-3 (Stat)

__Arguments:__ key, (_?type?_), selector.
__Result:__ type, existence, owner, and remaining lifetime.

* Never exposes ownership credentials.

### APP-OP-4 (Delete)

__Arguments:__ key, type, selector.
__Result:__ none.

### APP-OP-10 (Errors)

Operations fail with one of:

* `NotFound`: No live entry (or element) under the key.
* `PermissionDenied`: The caller is not the data owner.
* `Conflict`: A newer version exists.
* `Unsupported`: The operation or selector does not fit the entry type.
* `TooLarge`: Key, value or entry exceeds a node limit.
* `InvalidArgument`: Malformed key, selector or lifetime.
  + On a single a non-empty selector is `InvalidArgument`.
* `Timeout`: No answer in time.

## Guarantees

### APP-1 (Ownership)

Only the data owner is allowed to
update or delete the entry until it expires.
This holds for all types.
It holds per pair for dictionaries entries.

### APP-2 (Lifetime)

An entry lives for at most the *granted* lifetime
of the most recent successful `put`.
Other operations MUST NOT extend the lifetime of the value.

The granted lifetime MAY be shorter than requested.
The application MUST treat the granted lifetime as authoritative.

### APP-3 (Keep-alive)

If `KEEP_ALIVE` is set, the module refreshes the entry before it expires.
If a refresh is rejected permanently[^refresh_rejected_example], the module MUST stop refreshing and
report this to the application (_?how?_).

[^refresh_rejected_example]: E.g., on merger of two KIRA networks
  the data owner may change; further refreshes are denied.

### APP-4 (Consistency)

A `get` after a successful `put` _eventually_ returns that
value or a newer one.

### APP-5 (Delete)

After `delete`, `get` _eventually_ returns `NotFound`.
Other nodes cannot create the key until the deleted entry would have expired.

### APP-6 (Ordering)

Calls by the same node on the same key take effect in call order.

### APP-7 (Diagnostics)

The DHT module SHOULD offer a `dump_local()` operation
returning the DHT entries kept locally on the node.

### APP-8 (Bindings)

The DHT module MUST expose the operations to locally
running applications at the [Varlink]-interface `edu.kit.tm.telematics.kira.dht`.
The DHT module MAY expose the operations to remote applications.

# DHT Module

## Entry State

Each stored entry has the state below.
Single and Array entries carry one set of metadata for the whole entry.
Each Dictionary pair carries its own set.
Fields marked *wire* are carried in RPCs; fields marked *local* never leave the node.

### DHT-STATE-1 (Key ID)

Wire. NodeID-sized identifier of the entry ([ADR-0004](adr/0004-key-to-id-mapping.md)).

### DHT-STATE-2 (Type)

Wire. Single, Array or Dictionary.

### DHT-STATE-3 (Revision)

Wire. `u64`, set by the data owner.

### DHT-STATE-4 (Token)

Wire. Opaque ownership credential ([ADR-0001](adr/0001-owner-generated-token.md)).

### DHT-STATE-5 (Existence)

Wire. `false` marks a tombstone: the value is dropped, the metadata stays.

### DHT-STATE-6 (Value)

Wire. Must match the type.

### DHT-STATE-7 (Lifetime)

Local. Monotonic expiry time.

### DHT-STATE-8 (Remaining lifetime)

Wire. A duration derived from the lifetime.

### DHT-STATE-9 (Last restore)

Local. Time of the last restore sent or received for the entry.

## Parameters

The DHT module should be configurable by the operator.
The following parameters are supported.
They MAY differ between DHT module instances.

### PARAM-1 (Redundancy Factor)

*k*. Default: `max(3, bucket_size / 2)`, i.e. 10 with kirad's default bucket size of 20.

### PARAM-2 (Default Lifetime)

Default: 4 h. Current: `key_value_timeout`.

### PARAM-3 (Maximum Lifetime)

`max_lifetime`. Default: node configuration. New.

### PARAM-4 (Keep-alive Interval)

`keepalive_interval`. Default: 1 h. Current: `periodic_restore`.

### PARAM-5 (Restore Interval)

`restore_interval`. Default: 5 min. Current: `republish_suppression_window`.

### PARAM-6 (Collect Interval)

Default: 1 min, jitter 0.5–1.5×. Current: `collect_interval`.

### PARAM-7 (RPC Timeout)

Default: 5 s. Current: `DEFAULT_TIMEOUT`.

### PARAM-8 (Bucket Size)

`bucket_size`. The bucket size of kirad. Default: 20.

### PARAM-9 (Churn Window)

`churn_window`. Default: 10 s, the probing interval of kirad's close contacts
([DHT-23](#dht-23-churn-signal)).

### PARAM-10 (Churn Weights)

`churn_alpha_up`, `churn_alpha_down`. Default: 0.35 and 0.09 ([DHT-23](#dht-23-churn-signal)).

### PARAM-11 (Maximum Churn Delay)

`max_churn_delay`. Default: 60 s ([DHT-23](#dht-23-churn-signal)).

## RPC Handling

Supported RPCs:
- `Store`
- `Refresh`
- `Delete`
- `Fetch`
- `Stat`
- `Restore`
- `Pull`

### DHT-1 (Store)

The root validates a `Store` in the following order and rejects at the first failure:

1. Entry exists and its type differs: `Unsupported`.
2. Entry exists and the token differs: `Token`.
3. Revision is lower than the stored revision: `Outdated`.
4. Revision equals the stored revision and the value differs: `Outdated`.
5. Stored revision is `u64::MAX` and the revision would be higher: `RevisionExhausted`. (_?reset behaviour of revision?_)

If no entry exists, `Store` creates it.
The root records the token, revision, type and value from the request.
Additionally, it derives the lifetime (time value) based on the granted lifetime.

### DHT-2 (Authoritative Store)

A node accepts a `(Re)Store` regardless of token and revision rules
if no valid contact it knows is closer to the key than the sender.
The token in the `(Re)Store` overwrites the stored one.

### DHT-3 (Refresh)

The root validates a `Refresh` in the following order and rejects at the first failure:

1. Entry exists and its type differs: `Unsupported`.
2. Entry exists and the token differs: `Token`.
3. Revision is lower than the stored revision: `Outdated`.

The root derives the lifetime (time value) based on the granted lifetime.
It MUST NOT touch any other state.

### DHT-4 (Lifetime Policy)

The root grants `min(requested, max_lifetime)` and returns it.
`max_lifetime` is configurable ([PARAM-3](#param-3-maximum-lifetime)).

An authoritative store ([DHT-2](#dht-2-authoritative-store)) SHOULD NOT be subject
to the lifetime policy.

### DHT-5 (Delete)

The root validates a `Delete` in the following order and rejects at the first failure:

1. Entry exists and its type differs: `Unsupported`.
2. Entry exists and the token differs: `Token`.
3. Revision is lower or equal the stored revision: `Outdated`.

Replaces the stored value with a tombstone.
The tombstone keeps token and revision and expires with the entry.
Only the token holder can replace it.

### DHT-6 (Per-hop Entry Lookup)

Every overlay node on the path first checks its local state.
If it holds a live entry (as root, replica or cache), it answers the `Fetch` or `Stat`.
A dislodged entry is not used ([DHT-17](#dht-17-dislodgement)).
Otherwise, it forwards to the next overlay hop.
The root answers `NotFound` as the final verdict.

### DHT-7 (Stat)

`Stat` answers like `Fetch`, but returns metadata instead of values and never the token.
For dictionaries with a selector, pair metadata is added;
without a selector only entry metadata is returned.

### DHT-8 (No Stale Answers)

A node MUST NOT answer from an entry past its deadline, even if cleanup has not run yet.

### DHT-9 (No Lifetime Extension)

Fetch and Stat MUST NOT extend an entry's lifetime.

### DHT-10 (Revision Overflow)

Revisions MUST NOT wrap.
A data owner whose entry reached `u64::MAX` recovers by letting it expire.

## Replication and Churn

*k* is the redundancy factor: the number of replicas, excluding the root.

### DHT-11 (Root-driven State Replication)

After each accepted `Store`, the root relays the `Store` directly ([DHT-2](#dht-2-authoritative-store))
to the *k* closest valid contacts to the key ([ADR-0002](adr/0002-root-driven-replication.md)).
It carries the granted lifetime. No digest precedes it.
A `Refresh` is replicated by a `Restore` ([DHT-15](#dht-15-digest-restore)).
The root SHOULD take them from its local routing table ([KIRA-2](#kira-2-closest)).

### DHT-12 (Merge)

Single and Array entries are never merged; the highest revision wins.
Dictionaries are merged per pair, each pair by revision.

### DHT-13 (Proactive Restore)

On a contact event that makes a valid contact C appear, the root of an entry sends
an acknowledged `Restore` ([RPC-7](#rpc-7-restore-pull)) to C with the current revision number
if C is among the *k* closest valid contacts to the key.
The `Restore` carries the values, like the relayed `Store` of [DHT-11](#dht-11-root-driven-state-replication),
as C is expected not to hold them; split into datagrams, each acknowledged before the next.
The DHT module of C may not be up yet, so the root makes up to 5 attempts with
binary exponential backoff: attempt *i* (from 0) waits `3 s × 2^i`, jittered by ±50 %,
for the acknowledgement before the next attempt.
The `Restore` and each attempt are delayed by the churn delay ([DHT-23](#dht-23-churn-signal)).
If C is closer than the node, C becomes root and the node drains the entry
until C acknowledges the `Restore` ([DHT-24](#dht-24-draining)); then it is
a replica if it remains within the *k* closest.
Nodes that are not root MUST NOT push entries to closer nodes on contact events.

### DHT-14 (Periodic Restore)

Each replica restores every entry to
the *k* closest other nodes every `restore_interval` ([PARAM-5](#param-5-restore-interval))
by sending a `Restore` with the current revision number.
A node SHOULD skip the restore of an entry if it received a `Restore` with the
locally stored revision number for that entry within the interval.
A draining node whose hand-off failed restores the entry regardless, also if it is no replica,
and asks the closest of the *k* closest nodes for an acknowledgement ([DHT-24](#dht-24-draining)).
The timer MUST include random jitter (±50 %) to avoid synchronization and traffic spikes.

### DHT-15 (Digest Restore)

A one-way `Restore` carries a digest only (per element: selector, revision, existence, remaining lifetime, token).
An acknowledged `Restore` carries the values as well ([DHT-13](#dht-13-proactive-restore)),
except the one of a draining node ([DHT-24](#dht-24-draining)).
It is only answered if it asks for an acknowledgement:
once the receiver holds its elements, right away or after pulling the values it lacks.
The receiver pulls the values of the elements it lacks or holds in an older revision
from the sender of the `Restore` ([RPC-7](#rpc-7-restore-pull)).
A lost one-way `Restore` is repaired by the next periodic restore ([DHT-14](#dht-14-periodic-restore)).

### DHT-22 (Forwarding Restore)

A replica that received the values of elements of an entry, by a `Pull` ([DHT-15](#dht-15-digest-restore))
or an acknowledged `Restore` ([DHT-13](#dht-13-proactive-restore)),
MUST send a `Restore` of these elements, without acknowledgement, to the valid contacts
it knows that are closer to the key than itself or among the *k* closest to the key,
except the senders of the elements, if it knows a valid contact closer to the key than itself.
It sends it after a delay of 3 s, jittered by ±50 %, plus the churn delay ([DHT-23](#dht-23-churn-signal));
elements of the entry received meanwhile are sent with it.
A node that already holds the elements in that revision pulls nothing and forwards nothing.
A node that is no replica of the key drains the entry instead ([DHT-24](#dht-24-draining)).

The sender of an entry need not know the root: e.g. a node that stored an entry while isolated
restores it at a new contact C ([DHT-13](#dht-13-proactive-restore)), but C learned the root
before it held the entry, so no contact event makes C restore it there.
Neither does the periodic restore, as the restores of the sender keep suppressing that of C
([DHT-14](#dht-14-periodic-restore)).

### DHT-23 (Churn Signal)

A node measures how much its closest contacts change: per `churn_window`
([PARAM-9](#param-9-churn-window)), it counts the contact events that change the valid
contacts among the innermost 4 buckets, approximated by `closest(local, 4 × bucket_size)`
([PARAM-8](#param-8-bucket-size)), relative to `4 × bucket_size`.
The relative churn of each window updates a moving average
`churn += α × (relative − churn)`, with `α = churn_alpha_up` if the window's churn is higher
than the average and `churn_alpha_down` otherwise ([PARAM-10](#param-10-churn-weights)).

Proactive restores ([DHT-13](#dht-13-proactive-restore)) and their retries are delayed by
`min(churn × churn_window, max_churn_delay)` ([PARAM-11](#param-11-maximum-churn-delay)).

### DHT-24 (Draining)

A node drains an entry it holds until a closer node confirmed that it holds it;
it MUST NOT delete it as dislodged ([DHT-17](#dht-17-dislodgement)) before, as it may hold the only copy.
It drains an entry

* as root that hands it off to a closer contact C ([DHT-13](#dht-13-proactive-restore)), with the values; and
* as soon as it holds an entry it is neither root nor replica of, whatever its role was before:
  when its contacts change, or when it receives the entry, e.g. from a node that took it for the root
  ([DHT-22](#dht-22-forwarding-restore)).
  It sends an acknowledged digest only to the closest contact it knows to the key,
  after a delay like a forward and again with every periodic restore ([DHT-14](#dht-14-periodic-restore));
  the contact acknowledges it once it holds the entry ([DHT-15](#dht-15-digest-restore)).
  A dislodged entry that receives values again drains again, as they may be newer.

The draining ends as follows:

* Confirmed: C acknowledges the `Restore` of the hand-off; then the node is a replica, or dislodged.
* Failed: if all attempts of the hand-off fail, the node restores the entry with every periodic restore
  ([DHT-14](#dht-14-periodic-restore)): a digest to the *k* closest contacts to the key, of which the closest
  acknowledges it once it holds the entry, after pulling the values it lacks
  ([DHT-15](#dht-15-digest-restore)). That acknowledgement confirms the hand-off.
  Only C, or after a failed hand-off the closest of a periodic restore, confirms it.
* Root again: if no valid contact is closer to the key anymore, the node is root again and stops draining.
* Replica again: a dislodged node that is a replica of the key again stops draining.
  A former root keeps draining as replica until its hand-off is confirmed.
* The draining ends as well when the entry expires ([DHT-16](#dht-16-expiry)).

## Cleanup

### DHT-16 (Expiry)

Every node deletes entries after the end of their lifetime, including tombstones.
Cleanup runs periodically with jitter.

### DHT-17 (Dislodgement)

A node that is no replica of the key of an entry anymore (dislodged) drains it first
([DHT-24](#dht-24-draining)): it deletes it only once the closest node it knows confirmed that it holds it,
as it may hold the only copy, e.g. after receiving it from a node that didn't know the root.
The deletion runs with the periodic expiry ([DHT-16](#dht-16-expiry)), not on every contact event, to avoid flapping;
a node that is a replica again before the closest node confirmed stops draining.
Apart from draining, it MUST NOT restore a dislodged entry ([DHT-14](#dht-14-periodic-restore)).
As nothing keeps it up to date, it MUST NOT answer a `Fetch` or `Stat` with it
([DHT-6](#dht-6-per-hop-entry-lookup)); it forwards them instead.

## Data Owner Behaviour

### DHT-18 (Token)

The module derives the token from a node-local secret and the key ([ADR-0001](adr/0001-owner-generated-token.md)).

### DHT-19 (Revision source)

The module tracks the revision of each entry it owns.
If it does not know the revision (for example after a restart),
it MUST learn it with a Stat before the first Store and then use revision + 1.

### DHT-20 (Keep-alive)

For `KEEP_ALIVE` entries, the module sends a `Refresh` every `keepalive_interval` ([PARAM-4](#param-4-keep-alive-interval))
(with jitter) never later than half the granted lifetime.
If the root answers `Conflict` or `PermissionDenied`, it stops ([APP-3](#app-3-keep-alive)).

# KIRA Interface

What the DHT module needs from the kira routing daemon.

## Requirements on KIRA

### KIRA-1 (Own NodeID)

The module can read the node's own NodeID.

### KIRA-2 (Closest)

`closest(key, n)` returns up to *n* valid contacts, **strictly**
ordered by XOR distance to the key.
The notion of this function is the same as the existing `closest` function
in the R²/KAD implementation of `kira-rust`.

### KIRA-3 (Contact notifications)

The module MUST be notified when a contact becomes valid, becomes invalid, is removed or is replaced.

### KIRA-4 (Hop-wise delivery)

A key-based routed message is handed to the local DHT module at every overlay hop, which then forwards or terminates it.
The message SHOULD be sent using the fast-forwarding layer of KIRA.

### KIRA-5 (Direct send)

The module can send a message to a known contact along its path; responses return on the reversed route.
The message SHOULD be sent using the fast-forwarding layer of KIRA.

# RPCs

## Common Rules

### RPC-1 (Request and response)

Each RPC is a request with a nonce. The response echoes it.
Responses travel the reversed source route.

### RPC-2 (Routing modes)

- *Key-based routing (kbr)* messages are forwarded hop by hop; each hop may terminate them.
- *Direct (dr)* messages are sent to a known contact along its path.

### RPC-3 (Failure handling)

If no next hop exists, kirad answers with the existing `Error(DeadEnd)`.
The requester times out after the RPC timeout ([PARAM-7](#param-7-rpc-timeout)).
`Store`, `Delete`, `Refresh`, `Fetch` and `Stat` may be retried;
Store is idempotent through the revision rules.

### RPC-4 (Encoding)

Defined separately (currently in binrw formats).

## Messages

Common request fields are:
* `key_id`
* `type`
* `selector`

### RPC-5 (Store, Refresh, Delete)

* Direction: data owner -> root (kbr); root -> replicas (dr, [DHT-11](#dht-11-root-driven-state-replication)).
* Triggered by: `put`, `delete`, and keep-alive.
* The root relays an accepted `Write` or `Delete` to the replicas with the granted lifetime;
  the relayed `Store` is not answered.
* Request adds `revision`, `lifetime`, `token` and a mode:
    + `Write`: `value`. [DHT-1](#dht-1-store).
    + `Delete`: [DHT-5](#dht-5-delete).
    + `Refresh`: [DHT-3](#dht-3-refresh).
* Response `StoreRsp`: `Created` (new entry, pair or index) or `Updated`, each with the granted lifetime.
* Errors: `Unsupported`, `Token`, `NodeId`, `Outdated`, `RevisionExhausted`, `TooLarge`.

### RPC-6 (Fetch, Stat)

* Direction: requester -> first holder or root (hbh kbr).
* Triggered by: `get` and `stat`.
* Request adds mode:
    + `Value`: [DHT-6](#dht-6-per-hop-entry-lookup).
    + `Stat`: [DHT-7](#dht-7-stat).
* Response:
    + `Stats`: Response metadata (`type`, `revision`, `existence`, `remaining_lifetime` and pair metadata if a selector was given).
      Never the token.
    + `Value`: Response: `{ existence, remaining_lifetime, value(s) }`.
* Errors: `NotFound`

### RPC-7 (Restore, Pull)

* Direction: replica -> replica (dr).
* Triggered by: [DHT-11](#dht-11-root-driven-state-replication) (refresh), [DHT-13](#dht-13-proactive-restore), [DHT-14](#dht-14-periodic-restore), [DHT-22](#dht-22-forwarding-restore).
* `Restore`: `acknowledge` flag and list of elements `{ selector, revision, existence, remaining_lifetime, token }`,
  with acknowledgement also their values ([DHT-15](#dht-15-digest-restore)).
  With `acknowledge`, the receiver answers `Restored` once it holds the elements:
  right after merging the `Restore`, or after it pulled the values it lacks
  ([DHT-15](#dht-15-digest-restore)); not if a `Pull` fails.
  The sender retries until then ([DHT-13](#dht-13-proactive-restore), [DHT-24](#dht-24-draining)).
  Otherwise, it is fire-and-forget ([DHT-11](#dht-11-root-driven-state-replication), [DHT-14](#dht-14-periodic-restore), [DHT-22](#dht-22-forwarding-restore)).
* The receiver merges the `Restore` ([DHT-12](#dht-12-merge)).
  For the elements it lacks or holds in an older revision, it sends a `Pull` with their selectors
  to the sender of the `Restore`.
* Response `Pulled`:
    + The elements with their values, as many as fit into one datagram.
    + The receiver pulls the remaining elements again.
* `Pull` MAY be retried.
* Errors: `NotFound` (the sender no longer holds the entry).
* Whether a `Restore` is authoritative is decided by the receiver ([DHT-2](#dht-2-authoritative-store));
  the message carries no such flag.

# Optional Features

### OFR-1 (Pub/Sub)

A node subscribes to a key at the root.
The root keeps a subscription list with its own revision and a subscription time per subscriber.
The replica closest to the subscriber publishes updates (best-effort, no acknowledgement).
Subscriptions are soft state and renewed with jitter.
A subscription request carries the subscriber's known revision; if outdated, the publisher sends the newest version.
Additional RPCs: `Subscribe`, `Notify`. Additional application operation: `subscribe`.

### OFR-2 (Native Key-based Routing)

The fast-forwarding plane of KIRA MUST support key-based routing to
non-existing NodeIDs (closest node is responsible as "root").

[RPC-5](#rpc-5-store-refresh-delete) SHOULD be sent by native key-based routing
instead of hop-by-hop key-based routing (cf. [KIRA-4](#kira-4-hop-wise-delivery)).

### OFR-4 (Caching)

The node answering a `Fetch` caches the entry at the penultimate overlay hop.
The cache lifetime is inversely proportional to the overlay hop distance to the root
(the bucket depth of the closest node at the answering node), which prevents over-caching.
Caches are not part of the *k* closest and do not take part in restores.

[KIRA I-D]: https://datatracker.ietf.org/doc/draft-bless-rtgwg-kira/
[Kademlia paper]: https://homes.cs.aau.dk/~bnielsen/DSE04/papers/kademlia.pdf
[RFC 6940]: https://datatracker.ietf.org/doc/html/rfc6940
[MADR]: https://adr.github.io/madr/
[Varlink]: https://varlink.org/
