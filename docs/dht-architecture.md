# kira-dht: Architecture of the sans-IO core

Since commit `6f320b22` ("dht: Sans-IO core driven by a tokio driver"), the DHT core is a
plain state machine without IO, tokio or a clock. It lives in its own crate,
`kira-dht-core`; a thin tokio driver in `kira-dht` does the IO and feeds the core. This
document describes the architecture and how it differs from the previous, task-based
design.

## 1. Before and after

```
BEFORE                                         AFTER
──────                                         ─────
 varlink ─┐                                     varlink ─┐ Call{request, responder}
 kirad  ──┼─▶ Dht::run (tokio select!)          kirad  ──┼─▶ driver::run (tokio select!)   ◀── only async code
 UDP    ──┘     │                               UDP    ──┘     │ RequestId ↔ oneshot map
                │ FuturesUnordered                             │
                ▼                                              │ handle_input(Input, now)
        ┌─────────────────────┐                                │ handle_timeout(now)
        │ Rc<Inner>           │                                ▼        ▲ poll_output()
        │  RefCell<Store>     │◀── pull()                ┌────────────────────┐ poll_timeout()
        │  RefCell<Overlay>   │◀── restore_ack()         │ Dht  (&mut self)   │
        │  RefCell<Owned>     │◀── op futures            │  no tokio, no clock│
        │  RefCell<Queues>    │◀── ...                   │  no Rc/RefCell     │
        │  Transport(link,    │    (each awaits,         │  seeded StdRng     │
        │   oneshots, clock)  │     borrows on resume)   └────────────────────┘
        └─────────────────────┘
```

Before, the state was shared through `Rc<Inner>` and `RefCell`s (24 `borrow_mut()` calls)
by spawned futures that interleaved at their awaits. Now all of the state is owned by one
`&mut Dht`.

Why the change:

- **No runtime borrow panics.** A `RefCell` borrow held across an `.await`, or a handler
  calling into another one that borrows the same cell, panics at runtime, and the
  compiler can't rule it out. With `&mut self`, the borrow checker does.
- **Flows that are easy to reason about.** An operation's state is an explicit value
  instead of being spread over futures that resume at arbitrary points.
- **Deterministic tests.** The core takes the time from its caller and draws randomness
  from a seed, so tests run on a virtual clock instead of tokio's paused time, and a run
  can be repeated exactly.

## 2. Layers and modules

```
 kira-dht/src           the daemon: all IO
 ├── main.rs            wiring: UdpLink, kirad client, varlink server, driver::run;
 │                      converts kirad's contact events into the core's types
 ├── driver.rs          Call channel, UdpLink, run(): the only select! loop
 ├── secret.rs          token secret from a file or at random
 ├── socket.rs          systemd socket activation
 └── varlink/           front end; sends Calls, matches the Answer variant

 kira-dht-core/src      the sans-IO core
 ├── api.rs             Request, RequestId, Answer, Response = Result<Answer, Error>
 ├── entry.rs           data model: EntryType, Selector, Element, Entry, ...
 ├── node/              Dht: the protocol core
 │   ├── mod.rs           Input/Output, Purpose, receive/route/root/pull/restore
 │   ├── owner.rs         application operations: per-key queue + Op state machine
 │   ├── maintenance.rs   contact_appeared, periodic_restore, collect
 │   └── tests.rs         deterministic Sim (virtual clock, in-memory network)
 ├── transport.rs       pending RPCs by nonce, retries, outbox
 ├── store.rs           BTreeMap<KeyId, StoredEntry>
 ├── overlay.rs         BTreeMap<NodeId, Contact>; Node, Contact, ContactEvent
 ├── config.rs          jitter(rng, interval)
 └── rpc.rs, token.rs, key.rs   wire format, tokens, ids
```

`kira-dht-core` uses no `tokio`, `futures`, `Instant::now()`, `rand::rng()` or file
IO, and doesn't depend on `kira-northbound`: it has its own `Node`, `Contact` and
`ContactEvent`, which `kira-dht` converts from kirad's. Its only path to tokio is
`kira-r2kad` (for `NodeId`), which needs tokio's `sync` feature.

## 3. The core's contract (`node/mod.rs`)

```rust
Dht::new(config, secret, seed: u64, now: Instant)

handle_input(&mut self, Input, now)    Input  = Request(RequestId, Request) | Datagram(Vec<u8>) | Kira(KiraEvent)
handle_timeout(&mut self, now)
poll_output(&mut self) -> Option<Output>   Output = Datagram{to, datagram} | Response{id, response}
poll_timeout(&self) -> Option<Instant>
```

| Guarantee | Where |
|---|---|
| `handle_input` first runs `handle_timeout(now)`, so a late input never overtakes a due timeout, as in R2Kad. | `Dht::handle_input` |
| Time never goes back: `self.now = self.now.max(now)`. Everything inside reads `self.now`. | `Dht::handle_timeout` |
| `poll_output` returns all queued datagrams before any responses. | `Dht::poll_output` |
| `poll_timeout` is the minimum of collect, restore, keep-alive and the transport deadlines. | `Dht::poll_timeout` |
| Every `Input::Request(id, _)` gets exactly one `Output::Response{id, _}`, possibly within the same `handle_input` call (root or no kirad). | `owner.rs` (`respond`) |
| The core is deterministic: the same seed, inputs and times give the same outputs. | `StdRng` and `BTreeMap`s; tested by `simulations_repeat_exactly` |

The core never allocates a `RequestId`. The driver owns the id space, so no internal ids
have to be mapped back to callers (unlike in kira-r2kad).

## 4. Transport (`transport.rs`)

`Transport<P>` is generic over a *purpose* `P`, which tells the caller what a response or
failure belongs to. In the node, `P = Purpose`.

```
 request(to, body, attempts, purpose, now)
        │ fresh nonce (not in pending) → encode → outbox   (TooLarge ⇒ Err right away)
        ▼
   ┌──────────┐   datagram with that nonce   ┌───────────────────────────────┐
   │ pending  │ ───────────────────────────▶ │ receive() → Response(P, body) │
   │ by nonce │                              └───────────────────────────────┘
   └──────────┘
        │ deadline = now + rpc_timeout passes  (handle_timeout)
        ├── retries == 0 ──▶ returned as (P, RpcFailure::Timeout)
        ▼ retries > 0
   ┌──────────┐ deadline = now + jitter(rpc_timeout)
   │ retrying │ ────────────────────────────▶ dispatch again with a NEW nonce → pending
   └──────────┘
```

- `receive()` passes requests through (`Received::Request`). It drops malformed datagrams,
  unknown nonces, late responses and duplicates.
- `notify()` is fire-and-forget: one-way Restores and the `StoreDirect` relay.
- `send()` is for responses, which reuse the request's nonce.
- A new nonce per attempt means a late response to attempt *n* can't complete attempt
  *n+1*. It gets dropped.

## 5. How a response finds its continuation

The core has no futures; the purpose stored with each pending RPC says what to do when
its response or timeout arrives:

```
 transport.receive()  ─ Response(purpose, body) ─┐
 transport.handle_timeout() ─ (purpose, failure) ┤
                                                 ▼
                                    Dht::rpc_done(purpose, result)
              ┌──────────────────────────────────┼───────────────────────────────────┐
              ▼                                  ▼                                   ▼
 Purpose::Operation(key)          Purpose::Pull{from, key, needed}     Purpose::Restore{to, key, remaining}
  → resume_operation(key, r)       → pull_done: merge values, pull     → restore_acknowledged_done:
    (owner.rs, §6)                   again while some arrive              send next chunk on `Restored`
```

| Purpose | Attempts | Before |
|---|---|---|
| `Operation` (routed Store/Fetch of an app op) | 1 | 1 (`transport.request` without retry) |
| `Pull` | `REQUEST_ATTEMPTS = 3`, new nonce, jittered pause | `request_retrying` |
| `Restore` (acknowledged, DHT-13) | 5, each waiting `jitter(3 s × 2^i)` plus the churn delay; values, chunks one after another | async loop over chunks |
| `Restore` (acknowledged digest of a draining entry, DHT-24) | 3, like DHT-13; again with the next periodic restore | — |

## 6. Application operations (`node/owner.rs`)

### 6.1 Per-key queue

Operations on the same key take effect in call order. This is an explicit
`BTreeMap<KeyId, Queue{running, waiting}>`; it used to be a per-key queue of futures. A
key is present only while one of its operations runs.

```
 Input::Request(id, req)
        │
        ▼
 application ── DumpLocal ──▶ respond immediately (no key)
        │ key
        ▼
 enqueue(key) ── key busy ──▶ waiting.push_back(Operation)
        │ idle
        ▼
 begin(op) ──▶ (Op, Flow) ──▶ run(key) ──▶ drive(key, op, flow)
                                 ▲               │ routed(body)
                                 │      ┌────────┴──────────────────┐
                                 │      │ Answer(body)              │ Forward(next_hop, body)
                                 │      │ (we're root / no kirad)   │
                                 │      ▼                           ▼
                                 │  resume(op, Ok(body))     transport.request(.., 1, Operation(key))
                                 │      │ Flow::Send ⟲ loop   queue.running = Some(op); return
                                 │      │ Flow::Done                     ⋮
                                 │      ▼                     rpc_done → resume_operation(key, result)
                                 └── next waiting op, or remove key ◀──── resume → run
```

`drive` loops synchronously as long as the answers are local, which happens with no kirad
or when this node is the root. So an operation can start and finish inside a single
`handle_input` call; DHT-21 relies on this.

### 6.2 The `Op` state machine

```
 Op::Get(id)   ── Values/Error ──▶ respond, Done
 Op::Stat(id)  ── Stat/Error   ──▶ respond, Done
 Op::Put{..}    ┐
 Op::Delete{..} ├─ contains StoreOwned ── store_resume ──▶ StoreStep::{Send, Done}
 Op::Refresh{..}┘                                          │ Done
                                                           ▼
                                               store_step → stored(): respond / update keep-alive
```

`StoreOwned` handles the revision protocol (DHT-19):

```
                    revisions[key] known?
              ┌──────── no ─────────┐
              ▼                     │ yes
     LearningRevision               │
     (Fetch/Stat with owner fp)     │
              │ Stat → rev          │
              │ NotFound → 0        │
              ▼                     ▼
     Storing{ revision = known+1 (Refresh: known), resynced: false }
              │
              ├─ Stored ─────────────────────────▶ revisions[key] = rev; Done(Ok)
              ├─ Outdated{stored} & !resynced & !Refresh
              │        ─▶ Storing{stored+1, resynced: true}   (one resync only)
              └─ anything else ──────────────────▶ Done(Err)

 Refresh only: Done(Err(NotFound)) & !rewriting
        ─▶ rewriting = true; new StoreOwned(Write(kept.value))   (DHT-20: root lost it)
```

Revisions never wrap (DHT-10): `checked_add` turns an overflow into `Conflict`.

### 6.3 Keep-alive

`Owned.keep_alive` maps `(KeyId, Option<Selector>)` to `KeepAlive{due, refreshing, ...}`.
When one is due, `keep_alive()` queues an `Operation::Refresh(selector)` behind any
application operations on that key and sets `refreshing` so it isn't queued twice. If a
key gets deleted or overwritten while its refresh is queued, `begin` finds no entry and
skips the refresh.

## 7. Replication flows (`node/mod.rs`, `node/maintenance.rs`)

The protocol is the same as in the task-based design. Only how the waiting is done
changed:

```
 Root (store_at_root)                       Replica
 ────────────────────                       ───────
 Write/Delete ─ notify(StoreDirect) ──────▶ stored_direct   (one-way)
 Refresh      ─ notify(Restore digest) ───▶ restored ─▶ store.restore → needed?
                                                         │
                                  ◀── request(Pull, 3, Purpose::Pull{needed}) ──┘
 pulled(): ≤ RESTORE_BUDGET ───────────────▶ pull_done: merge; pull again while values arrive

 contact_appeared (DHT-13)
   restore_acknowledged ─ request_within(Restore{ack, values}, backoff, Purpose::Restore{attempt, remaining}) ─▶
                         ◀── Restored ── next chunk … until remaining is empty
```

`collect`, `periodic_restore` and `keep_alive` are timers in `handle_timeout`. Their next
due times (`next_collect`, `next_restore` and the minimum `KeepAlive.due`) feed
`poll_timeout`.

## 8. Driver (`driver.rs`)

```rust
loop {
    while let Some(out) = dht.poll_output() { send datagram | responders.remove(id)?.send(resp) }
    select! {
        call  = calls.recv()    => { id = next_id++; responders.insert(id, tx); handle_input(Request(id, req)) }
        dgram = link.receive()  => handle_input(Datagram(dgram))
        ev    = kira.recv()     => handle_input(Kira(ev))
        ()    = sleep_until(dht.poll_timeout()) => handle_timeout(now())
    }
}
```

- `now()` is `tokio::time::Instant::now().into_std()`, so a paused tokio clock still works
  if anyone needs it.
- The loop ends when all `CallSender`s are dropped.
- `UdpLink` sends through the non-blocking std socket, because tokio's `try_send_to`
  drops the first datagrams until the reactor has seen the socket writable.
- `main.rs` seeds the core with `rand::random()`. Determinism therefore only applies when
  a seed is chosen, as in the tests.

## 9. Tests (`node/tests.rs`)

```
 Sim { now (virtual), nodes: BTreeMap<addr, Dht>, in_flight: VecDeque, down, sent, responses, client inbox }

  submit(addr, Request) ─▶ handle_input ─▶ settle(): drain outputs, deliver in_flight FIFO,
                                                     until quiet
  advance(d) / run_until(t): jump now to the next poll_timeout of any node, handle_timeout, settle
```

- The node tests use no tokio; the crate needs no `tokio/test-util` dev-dependency.
- `set_down(addr)` drops datagrams, which is how the timeout and retry tests work.
  `sent`/`sent_by` count datagrams; `unreachable_root` uses them to check that the routed
  request is sent exactly once.
- A raw client at address `::ff` (`rpc`/`store`/`fetch`) sends handcrafted RPCs for the
  protocol-level tests.
- `simulations_repeat_exactly` runs the same scenario twice and compares the results.
- `transport.rs` and `driver.rs` have unit tests of their own.

## 10. Review notes and open points

1. **`owner.rs` `drive`/`run`/`resume_operation`** is the most intricate part. A key must
   leave `operations` exactly when its queue is empty, and `running` must be set before
   `drive` returns `true`.
2. **Invariants written as `expect`/`unreachable!`** in the core:
   - `drive`: `Routed::Drop => unreachable!` is safe because `routed()` answers locally
     when `overlay` is `None`.
   - `drive`: `expect("running")` is safe because `enqueue` inserts the key before `run`.
   - `begin`: `DumpLocal => unreachable!` is safe because `DumpLocal` has no key, so it's
     never queued.
   - `stored`: `Get | Stat => unreachable!` is safe because only storing ops reach it.
   - `chunks`: `expect("never empty")`; `transport`: `expect("just found")`;
     `receive`: one `unreachable!()`.

   These are local invariants. Unlike the old `RefCell` borrows, none depends on which
   future runs when. Several could be removed by restructuring the types.
3. **There is no cancellation.** A caller that drops its responder doesn't stop the
   operation; the driver just discards the answer. An `Input::Cancel(RequestId)` would be
   easy to add.
4. **Cost of the timer checks.** `handle_timeout`, which runs on every input, scans the
   transport's pending map and the keep-alive map, and `poll_timeout` scans them again.
   That's O(n) per input, which is fine at the expected sizes. A `BTreeMap<Instant, _>`
   index would fix it if needed.
5. **tokio remains in the core's dependency tree** through `kira-r2kad`, which
   `kira-dht-core` needs only for `NodeId`. Making tokio optional in `kira-r2kad` (see its
   FIXME) would remove it.
