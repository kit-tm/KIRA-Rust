//! The [DHT core](Dht):
//! Answers and forwards RPCs, runs the application operations and keeps entries
//! of the DHT replicated.

use std::{
    collections::{
        BTreeMap,
        BTreeSet,
        VecDeque,
    },
    net::Ipv6Addr,
    time::{
        Duration,
        Instant,
    },
};

pub use config::Config;
use kira_r2kad::domain::NodeId;
use rand::{
    RngExt as _,
    SeedableRng as _,
    rngs::StdRng,
};

use crate::{
    api::{
        Request,
        RequestId,
        Response,
    },
    entry::{
        EntryType,
        Selector,
    },
    key::KeyId,
    overlay::{
        ContactEvent,
        Node,
        Overlay,
    },
    rpc::{
        Body,
        FetchMode,
        FetchReq,
        List,
        Message,
        Origin,
        PullReq,
        PulledRsp,
        RestoreReq,
        RpcError,
        StatRsp,
        StoreReq,
        StoreRsp,
        ValuesRsp,
        WireElement,
        WireOption,
        WireUnit,
        WireUnitValue,
        restore_entry,
        wire_units,
    },
    store::{
        RestoreEntry,
        Store,
        StoreError,
        StoreMode,
        StoreRequest,
        Target,
        Units,
    },
    token::Secret,
    transport::{
        Received,
        RpcFailure,
        Transport,
    },
    util::jitter,
};

mod churn;
mod config;
mod maintenance;
mod owner;
#[cfg(test)]
mod tests;

/// What kirad tells the DHT core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KiraEvent {
    /// Connected to kirad.
    ///
    /// Contact notifications for all valid contacts follow.
    Connected(Node),
    /// A contact notification.
    Contact(ContactEvent),
    /// Lost the connection to kirad.
    ///
    /// Until it reconnects, this node is the root of every key for its own operations
    /// (DHT-21).
    Disconnected,
}

/// An input of the DHT core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// An application operation.
    ///
    /// Answered by an [Output::Response] with the same [RequestId].
    Request(RequestId, Request),
    /// A datagram received from another DHT module.
    Datagram(Vec<u8>),
    /// A notification of kirad.
    Kira(KiraEvent),
}

/// An output of the DHT core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// Send `datagram` to the DHT module of the node with the address `to`.
    Datagram {
        /// IPv6 address of the node.
        to: Ipv6Addr,
        /// The encoded message.
        datagram: Vec<u8>,
    },
    /// The answer to the [Input::Request] `id`.
    Response {
        /// The request.
        id: RequestId,
        /// Its result.
        response: Response,
    },
}

/// What a pending RPC of this node is for.
#[derive(Debug)]
enum Purpose {
    /// The current operation on the key, see [owner].
    Operation(KeyId),
    /// Pulling the `needed` units of `key` from `from`, the sender of a Restore, which is
    /// acknowledged once they are merged if it asked for it.
    Pull {
        from: Origin,
        key: KeyId,
        needed: Units,
        acknowledge: Option<Acknowledge>,
    },
    /// Attempt `attempt` of `attempts` of the acknowledged Restore `chunk` of `key` at
    /// `to`, followed by the `remaining` chunks; a hand-off of a draining entry if
    /// `handoff`.
    Restore {
        to: Ipv6Addr,
        key: KeyId,
        chunk: Body,
        attempt: u32,
        attempts: u32,
        handoff: bool,
        remaining: VecDeque<Body>,
    },
}

/// A proactive restore waiting for its time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scheduled {
    /// An acknowledged Restore of `key` at the new contact `to` (DHT-13); the hand-off to
    /// a new root if `handoff`.
    Restore {
        to: Ipv6Addr,
        key: KeyId,
        handoff: bool,
    },
    /// The acknowledged digest of the draining entry `key` at the closest contact
    /// (DHT-24).
    Drain { key: KeyId },
    /// A one-way Restore of the `units` of `key` this node received from the nodes `from`
    /// at its closer contacts (DHT-22).
    Forward {
        key: KeyId,
        units: Units,
        from: BTreeSet<NodeId>,
    },
}

/// The acknowledgement a received Restore asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Acknowledge {
    to: Ipv6Addr,
    nonce: u64,
}

/// One attempt of an acknowledged Restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attempt {
    to: Ipv6Addr,
    key: KeyId,
    /// Counted from 0.
    number: u32,
    /// Number of attempts.
    of: u32,
    /// The hand-off of a draining entry (DHT-24).
    handoff: bool,
}

/// An entry this node holds until a closer node confirmed that it holds it (DHT-24).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Draining {
    kind: Drain,
    /// The node the entry is handed off to.
    to: Ipv6Addr,
    /// Periodic restores confirm the hand-off at the closest replica: the proactive
    /// restore of a hand-off failed, or the entry is dislodged.
    fallback: bool,
}

/// Why an entry drains (DHT-24).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Drain {
    /// This node was root and handed the entry off to a closer contact.
    HandOff,
    /// This node is no replica of the key anymore (DHT-17).
    Dislodge,
}

/// Attempts of a Pull without a response.
const REQUEST_ATTEMPTS: usize = 3;

/// Delay of forwarding received elements, jittered (DHT-22): the elements of a key that
/// arrive in several datagrams are forwarded at once.
const FORWARD_DELAY: Duration = Duration::from_secs(3);

/// Attempts of a proactive Restore without an acknowledgement (DHT-13).
const RESTORE_ATTEMPTS: u32 = 5;

/// Attempts of the acknowledged periodic Restore of a draining entry (DHT-24); the next
/// periodic restore tries again.
const FALLBACK_ATTEMPTS: u32 = 3;

/// How long the first attempt of a proactive Restore waits for its acknowledgement;
/// doubled for each further attempt (DHT-13).
const RESTORE_RETRY: Duration = Duration::from_secs(3);

/// Budget for the units of one Restore or Pulled datagram, below
/// [MAX_DATAGRAM](crate::rpc::MAX_DATAGRAM).
const RESTORE_BUDGET: usize = 48 * 1024;

/// The DHT core of this node.
///
/// The core does no IO and never reads a clock: It's a state machine driven by
/// [Input]s and timeouts, at the time the driver provides. It queues responses
/// and datagrams to be sent as [Output]s. Randomness, e.g. for nonces and jitter,
/// comes from a seed, so a core is deterministic given its seed, inputs and times.
///
/// # Usage
///
/// ```no_run
/// use std::time::Instant;
///
/// use kira_dht_core::{Dht, dht::{Config, Input, Output}, Secret};
///
/// # let (secret, seed) = (Secret::from([0; 32]), 0);
/// let mut dht = Dht::new(Config::default(), secret, seed, Instant::now());
/// # let inputs: Vec<Input> = Vec::new();
/// for input in inputs {
///     dht.handle_input(input, Instant::now());
///     while let Some(output) = dht.poll_output() {
///         match output {
///             Output::Datagram { to, datagram } => todo!("send to the DHT module at `to`"),
///             Output::Response { id, response } => todo!("answer the request `id`"),
///         }
///     }
///     // call `dht.handle_timeout(Instant::now())` at `dht.poll_timeout()`
/// }
/// ```
///
/// The crate `kira-dht` drives the core on tokio.
#[derive(Debug)]
pub struct Dht {
    config: Config,
    secret: Secret,
    /// Jitter of timers.
    rng: StdRng,
    /// The time of the current input or timeout.
    now: Instant,
    transport: Transport<Purpose>,
    store: Store,
    /// [`None`] while not connected to kirad.
    overlay: Option<Overlay>,
    /// The entries this node owns.
    owned: owner::Owned,
    /// Application operations per key.
    operations: owner::Operations,
    /// Answers to application operations.
    responses: VecDeque<(RequestId, Response)>,
    next_collect: Instant,
    next_restore: Instant,
    /// How much the closest contacts change (DHT-23).
    churn: churn::Churn,
    /// Proactive restores and when they are due.
    scheduled: Vec<(Instant, Scheduled)>,
    /// Entries not yet handed off to a closer node (DHT-24).
    draining: BTreeMap<KeyId, Draining>,
    /// Entries this node is no replica of that a closer node confirmed to hold: deleted
    /// by the next collect (DHT-17).
    dislodged: BTreeSet<KeyId>,
}

/// How a key-based routed request continues at this node.
enum Routed {
    /// Answered here.
    Answer(Body),
    /// Forwarded to the next hop.
    Forward(Ipv6Addr, Body),
}

impl Dht {
    /// Creates a new DHT core at the time `now`.
    ///
    /// It's not connected to kirad until [KiraEvent::Connected].
    /// `seed` seeds the randomness of the core, e.g. nonces and jitter.
    pub fn new(config: Config, secret: Secret, seed: u64, now: Instant) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let transport = Transport::new(config.rpc_timeout, rng.random());
        let next_collect = now + jitter(&mut rng, config.collect_interval);
        // entries are restored at most once per interval, so check more often
        let next_restore = now + jitter(&mut rng, config.restore_interval / 2);
        Self {
            transport,
            store: Store::new(config.max_value_size),
            overlay: None,
            owned: owner::Owned::default(),
            operations: owner::Operations::default(),
            responses: VecDeque::new(),
            next_collect,
            next_restore,
            churn: churn::Churn::new(&config, now),
            scheduled: Vec::new(),
            draining: BTreeMap::new(),
            dislodged: BTreeSet::new(),
            config,
            secret,
            rng,
            now,
        }
    }

    /// Handles an input at the time `now`.
    ///
    /// Timeouts due by `now` are handled first.
    pub fn handle_input(&mut self, input: Input, now: Instant) {
        self.handle_timeout(now);
        match input {
            Input::Request(id, request) => self.application(id, request),
            Input::Datagram(datagram) => self.receive(&datagram),
            Input::Kira(event) => self.kira(event),
        }
        self.reconcile_draining();
        debug_assert!(
            self.roles_consistent(),
            "an entry is dislodged without draining"
        );
    }

    /// Handles the timeouts due by `now`.
    ///
    /// The next one is due at [Dht::poll_timeout].
    pub fn handle_timeout(&mut self, now: Instant) {
        // the time never goes back
        self.now = self.now.max(now);
        let now = self.now;
        for (purpose, failure) in self.transport.handle_timeout(now) {
            self.rpc_done(purpose, Err(failure));
        }
        if self.next_collect <= now {
            self.collect();
            self.next_collect = now + jitter(&mut self.rng, self.config.collect_interval);
        }
        if self.next_restore <= now {
            self.periodic_restore();
            self.next_restore = now + jitter(&mut self.rng, self.config.restore_interval / 2);
        }
        if self.next_keep_alive().is_some_and(|due| due <= now) {
            self.keep_alive();
        }
        let (due, waiting) = std::mem::take(&mut self.scheduled)
            .into_iter()
            .partition(|(due, _)| *due <= now);
        self.scheduled = waiting;
        for (_, task) in due {
            self.run_scheduled(task);
        }
    }

    /// The next output, if any.
    pub fn poll_output(&mut self) -> Option<Output> {
        if let Some((to, datagram)) = self.transport.poll_datagram() {
            return Some(Output::Datagram { to, datagram });
        }
        self.responses
            .pop_front()
            .map(|(id, response)| Output::Response { id, response })
    }

    /// Next time [Dht::handle_timeout] has to be called.
    pub fn poll_timeout(&self) -> Option<Instant> {
        [
            Some(self.next_collect),
            Some(self.next_restore),
            self.next_keep_alive(),
            self.transport.poll_timeout(),
            self.scheduled.iter().map(|(due, _)| *due).min(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Answers the application operation `id`.
    fn respond(&mut self, id: RequestId, response: Response) {
        self.responses.push_back((id, response));
    }

    /// Sends `message` to `to`; best effort.
    fn send(&mut self, to: Ipv6Addr, message: &Message) {
        if let Err(e) = self.transport.send(to, message) {
            tracing::debug!(%to, error = %e, "Sending failed");
        }
    }

    /// This node as origin of requests.
    ///
    /// [`None`] while not connected to kirad.
    fn origin(&self) -> Option<Origin> {
        self.overlay.as_ref().map(|overlay| Origin {
            id: overlay.local().id,
            address: overlay.local().address,
        })
    }

    /// Applies a notification of kirad.
    fn kira(&mut self, event: KiraEvent) {
        let appeared = match event {
            KiraEvent::Connected(node) => {
                tracing::info!(node_id = %node.id, "Joined the overlay");
                self.overlay = Some(Overlay::new(node));
                None
            }
            KiraEvent::Disconnected => {
                tracing::info!("Left the overlay");
                self.overlay = None;
                None
            }
            KiraEvent::Contact(event) => {
                if self.is_inner_change(&event) {
                    self.churn.record(self.now);
                }
                self.overlay
                    .as_mut()
                    .and_then(|overlay| overlay.apply(event).cloned())
            }
        };
        self.settle_draining();
        if let Some(contact) = appeared {
            self.contact_appeared(&contact);
        }
    }

    /// The churn signal, for tests.
    #[cfg(test)]
    fn clone_churn(&self) -> churn::Churn {
        self.churn.clone()
    }

    /// Runs `task` after `base` plus the churn delay (DHT-23); right away if both are zero.
    fn schedule(&mut self, base: Duration, task: Scheduled) {
        let delay = base + self.churn.delay(self.now);
        if delay.is_zero() {
            self.run_scheduled(task);
        } else {
            self.scheduled.push((self.now + delay, task));
        }
    }

    /// Runs a scheduled proactive restore.
    fn run_scheduled(&mut self, task: Scheduled) {
        match task {
            Scheduled::Restore { to, key, handoff } => self.restore_acknowledged(to, key, handoff),
            Scheduled::Forward { key, units, from } => self.forward(key, &units, &from),
            Scheduled::Drain { key } => {
                if self.draining.contains_key(&key) {
                    self.restore_draining(key);
                }
            }
        }
    }

    /// Whether `event` changes the valid contacts among the innermost 4 buckets (DHT-23).
    ///
    /// Notifications of contacts that stay valid or invalid change nothing.
    fn is_inner_change(&self, event: &ContactEvent) -> bool {
        let Some(overlay) = &self.overlay else {
            return false;
        };
        let local = overlay.local().id;
        let inner = |id: &NodeId| {
            id != &local
                && overlay.closer_than(&local, id) < churn::Churn::observed(self.config.bucket_size)
        };
        match event {
            ContactEvent::Valid(contact) => !overlay.contains(&contact.id) && inner(&contact.id),
            ContactEvent::Invalid(contact) | ContactEvent::Removed(contact) => {
                overlay.contains(&contact.id) && inner(&contact.id)
            }
            ContactEvent::Replaced { old, new } => {
                (overlay.contains(&old.id) && inner(&old.id))
                    || (new.valid && !overlay.contains(&new.id) && inner(&new.id))
            }
        }
    }

    /// Handles a datagram from another DHT module.
    fn receive(&mut self, datagram: &[u8]) {
        let Message { nonce, body, .. } = match self.transport.receive(datagram) {
            None => return,
            Some(Received::Response(purpose, body)) => return self.rpc_done(purpose, Ok(body)),
            Some(Received::Request(message)) => message,
        };

        match body {
            body @ (Body::Store(_) | Body::Fetch(_)) => {
                let origin = match &body {
                    Body::Store(request) => request.origin,
                    Body::Fetch(request) => request.origin,
                    _ => unreachable!(),
                };
                match self.route(body) {
                    Routed::Answer(body) => self.send(origin.address, &Message::new(nonce, body)),
                    // the response goes straight to the origin
                    Routed::Forward(next_hop, body) => {
                        self.send(next_hop, &Message::new(nonce, body))
                    }
                }
            }
            Body::StoreDirect(request) => self.stored_direct(request),
            Body::Restore(request) => {
                let acknowledge = request.acknowledge.then_some(Acknowledge {
                    to: request.origin.address,
                    nonce,
                });
                self.restored(request, acknowledge);
            }
            Body::Pull(request) => {
                let to = request.origin.address;
                let body = self.pulled(request);
                self.send(to, &Message::new(nonce, body));
            }
            _ => unreachable!("responses are taken by the transport"),
        }
    }

    /// Continues what a pending RPC was sent for with its response or failure.
    fn rpc_done(&mut self, purpose: Purpose, result: Result<Body, RpcFailure>) {
        match purpose {
            Purpose::Operation(key) => self.resume_operation(key, result.map_err(Into::into)),
            Purpose::Pull {
                from,
                key,
                needed,
                acknowledge,
            } => self.pull_done(from, key, needed, acknowledge, result),
            Purpose::Restore {
                to,
                key,
                chunk,
                attempt,
                attempts,
                handoff,
                remaining,
            } => {
                let attempt = Attempt {
                    to,
                    key,
                    number: attempt,
                    of: attempts,
                    handoff,
                };
                self.restore_acknowledged_done(attempt, chunk, remaining, result)
            }
        }
    }

    /// Answers a Store or Fetch here or forwards it to the next hop.
    fn route(&mut self, body: Body) -> Routed {
        let (key, hops) = match &body {
            Body::Store(request) => (request.key, request.hops),
            Body::Fetch(request) => (request.key, request.hops),
            _ => return Routed::Answer(Body::Error(RpcError::Invalid)),
        };

        // TODO: Figure out if we should answer Store/Fetch RPCs while not connected to kirad
        if self.overlay.as_ref().is_none() {
            tracing::warn!(?body, "Answering RPC while not connected to kirad");
        }

        // every node on the path answers a Fetch or Stat if it holds a live entry as replica (DHT-6)
        // a dislodged entry may be outdated, so it isn't used (DHT-17)
        if let Body::Fetch(request) = &body
            && self
                .overlay
                .as_ref()
                .is_none_or(|overlay| overlay.is_replica(&key, self.config.redundancy))
            && self.store.get(&key, self.now).is_some()
        {
            return Routed::Answer(self.fetched(request));
        }

        let next_hop = self
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.next_hop(&key).map(|contact| contact.address));
        match next_hop {
            Some(_) if hops >= self.config.max_hops => {
                Routed::Answer(Body::Error(RpcError::HopLimit))
            }
            Some(next_hop) => Routed::Forward(next_hop, body.with_hop()),
            // this node is the root
            None => Routed::Answer(self.answer_at_root(body)),
        }
    }

    /// Answers a Store or Fetch as root of its key.
    fn answer_at_root(&mut self, body: Body) -> Body {
        match body {
            Body::Store(request) => self.store_at_root(request),
            Body::Fetch(request) => self.fetched(&request),
            _ => Body::Error(RpcError::Invalid),
        }
    }

    /// Validates and applies a Store at the root and replicates the
    /// result to the other replicas.
    fn store_at_root(&mut self, request: StoreReq) -> Body {
        let target = match Target::new(request.entry_type.into(), request.selector.clone().into()) {
            Ok(target) => target,
            Err(e) => return Body::Error(e.into()),
        };
        let units = match &target {
            Target::Pair(id) => Units::Pairs([id.clone()].into()),
            _ => Units::All,
        };
        let refresh = matches!(request.mode, crate::rpc::WireStoreMode::Refresh);
        let result = self.store.store(
            StoreRequest {
                key: request.key,
                target,
                revision: request.revision,
                lifetime: request.lifetime.into(),
                token: request.token,
                mode: StoreMode::from(request.mode.clone()),
            },
            self.config.max_lifetime,
            self.now,
        );
        match result {
            Ok(stored) => {
                if refresh {
                    self.replicate_refresh(request.key, units);
                } else {
                    self.relay(StoreReq {
                        lifetime: stored.lifetime().into(),
                        ..request
                    });
                }
                Body::Stored(StoreRsp {
                    created: matches!(stored, crate::store::Stored::Created(_)),
                    lifetime: stored.lifetime().into(),
                })
            }
            Err(e) => Body::Error(e.into()),
        }
    }

    /// Answers a Fetch or Stat from the local store.
    fn fetched(&self, request: &FetchReq) -> Body {
        let entry_type = request.entry_type.0.map(EntryType::from);
        let selector: Option<Selector> = request.selector.clone().into();
        let result = match &request.mode {
            FetchMode::Values => self
                .store
                .fetch(&request.key, entry_type, selector.as_ref(), self.now)
                .map(|entry| {
                    Body::Values(ValuesRsp {
                        entry_type: entry.entry_type.into(),
                        elements: List(
                            entry
                                .elements
                                .into_iter()
                                .map(|element| WireElement {
                                    selector: element.selector.into(),
                                    lifetime: element.lifetime.into(),
                                    value: element.value.into(),
                                })
                                .collect(),
                        ),
                    })
                }),
            FetchMode::Stat(owner) => self
                .store
                .stat(&request.key, entry_type, selector.as_ref(), owner, self.now)
                .map(|stat| {
                    Body::Stat(StatRsp {
                        entry_type: stat.entry_type.into(),
                        exists: stat.exists,
                        revision: stat.revision,
                        lifetime: stat.lifetime.into(),
                        owned: stat.owned,
                        element: WireOption(stat.element.map(Into::into)),
                    })
                }),
        };
        result.unwrap_or_else(|e| Body::Error(e.into()))
    }

    /// Whether `sender` is authoritative for `key` from this node's view (DHT-2).
    fn is_authoritative(&self, key: &KeyId, sender: &NodeId) -> bool {
        self.overlay
            .as_ref()
            .is_some_and(|overlay| overlay.is_authoritative(key, sender))
    }

    /// Merges the digest of a Restore and pulls the values this node needs from its
    /// sender (DHT-15).
    ///
    /// A Restore asking for an acknowledgement is acknowledged once this node holds its
    /// units: right away, or after pulling the values it lacks (DHT-15).
    fn restored(&mut self, request: RestoreReq, acknowledge: Option<Acknowledge>) {
        let authoritative = self.is_authoritative(&request.key, &request.origin.id);
        // a proactive restore carries the values instead of a digest (DHT-13)
        let received = request
            .units
            .0
            .iter()
            .any(|unit| unit.value.0.is_some())
            .then(|| {
                let pairs: BTreeSet<String> = request
                    .units
                    .0
                    .iter()
                    .filter_map(|unit| unit.key.0.as_ref().map(|id| id.0.clone()))
                    .collect();
                if pairs.is_empty() {
                    Units::All
                } else {
                    Units::Pairs(pairs)
                }
            });
        let needed = restore_entry(request.entry_type, request.units.0).and_then(|entry| {
            self.store
                .restore(request.key, entry, authoritative, self.now)
        });
        match (needed, acknowledge) {
            (Some(needed), _) => self.pull(request.origin, request.key, needed, acknowledge),
            (None, Some(acknowledge)) => self.acknowledge(acknowledge),
            (None, None) => {}
        }
        if let Some(units) = received {
            self.dislodged.remove(&request.key);
            self.forward_received(request.origin, request.key, &units);
        }
    }

    /// Answers a Pull with the needed units of the entry, as many as fit into one
    /// datagram.
    fn pulled(&self, request: PullReq) -> Body {
        let key = request.key;
        let Some(needed) = request.needed() else {
            return Body::Error(RpcError::Invalid);
        };
        let Some(entry) = self.store.restore_entry(&key, &needed, false, self.now) else {
            return Body::Error(RpcError::NotFound);
        };
        let (entry_type, units) = wire_units(entry);
        Body::Pulled(PulledRsp {
            entry_type,
            units: List(chunks(units).into_iter().next().unwrap_or_default()),
        })
    }

    /// The *k* closest contacts to `key`, if this node is a replica of `key`.
    fn other_replicas(&self, key: &KeyId) -> Vec<Ipv6Addr> {
        match &self.overlay {
            Some(overlay) => overlay
                .other_replicas(key, self.config.redundancy)
                .into_iter()
                .map(|contact| contact.address)
                .collect(),
            None => Vec::new(),
        }
    }

    /// Relays a Write or Delete the root accepted directly to the *k* closest contacts to
    /// the key, which store it without a digest round trip (DHT-11).
    ///
    /// `request` carries the granted lifetime.
    fn relay(&mut self, request: StoreReq) {
        let replicas = self.other_replicas(&request.key);
        let Some(origin) = self.origin() else {
            return;
        };
        if replicas.is_empty() {
            return;
        }
        self.store.mark_restored(&request.key, self.now);
        let body = Body::StoreDirect(StoreReq { origin, ..request });
        for replica in replicas {
            if let Err(e) = self.transport.notify(replica, body.clone()) {
                tracing::warn!(to = %replica, error = %e, "Relaying a store failed");
            }
        }
    }

    /// Restores the refreshed `units` of `key` at the *k* closest contacts to it with a
    /// digest: replicas with the current revision only take the new lifetime (DHT-15).
    fn replicate_refresh(&mut self, key: KeyId, units: Units) {
        let replicas = self.other_replicas(&key);
        if replicas.is_empty() {
            return;
        }
        self.store.mark_restored(&key, self.now);
        for replica in replicas {
            self.restore(replica, key, &units);
        }
    }

    /// Applies a Write or Delete relayed by the root (DHT-11).
    ///
    /// Authoritative if no valid contact is closer to the key than the sender (DHT-2);
    /// otherwise, e.g. while the overlay views differ, the rules of the root apply.
    fn stored_direct(&mut self, request: StoreReq) {
        let authoritative = self.is_authoritative(&request.key, &request.origin.id);
        let key = request.key;
        let target = match Target::new(request.entry_type.into(), request.selector.into()) {
            Ok(target) => target,
            Err(e) => {
                tracing::debug!(%key, error = ?e, "Relayed store not applied");
                return;
            }
        };
        let request = StoreRequest {
            key,
            target,
            revision: request.revision,
            lifetime: request.lifetime.into(),
            token: request.token,
            mode: StoreMode::from(request.mode),
        };
        let result = if authoritative {
            self.store.store_authoritative(request, self.now)
        } else {
            self.store
                .store(request, self.config.max_lifetime, self.now)
                .map(|_| ())
        };
        match result {
            // a newer revision may reach a dislodged entry: it drains again (DHT-24)
            Ok(()) => {
                self.dislodged.remove(&key);
            }
            Err(e) => tracing::debug!(%key, authoritative, error = ?e, "Relayed store not applied"),
        }
    }

    /// Forwards the `units` of `key` this node received from `from` after
    /// `jitter(FORWARD_DELAY)` plus the churn delay (DHT-22).
    ///
    /// The node that sent the entry may not know the root: otherwise the entry would wait
    /// for the periodic restore of a node that knows it, which the restores of the sender
    /// keep suppressing (DHT-14). Elements of the key received meanwhile join the forward.
    fn forward_received(&mut self, from: Origin, key: KeyId, units: &Units) {
        let pending = self.scheduled.iter_mut().find_map(|(_, task)| match task {
            Scheduled::Forward {
                key: scheduled,
                units,
                from,
            } if *scheduled == key => Some((units, from)),
            _ => None,
        });
        if let Some((scheduled, senders)) = pending {
            *scheduled = match (std::mem::replace(scheduled, Units::All), units) {
                (Units::Pairs(mut pairs), Units::Pairs(more)) => {
                    pairs.extend(more.iter().cloned());
                    Units::Pairs(pairs)
                }
                _ => Units::All,
            };
            senders.insert(from.id);
            return;
        }
        let delay = jitter(&mut self.rng, FORWARD_DELAY);
        let task = Scheduled::Forward {
            key,
            units: units.clone(),
            from: BTreeSet::from([from.id]),
        };
        self.schedule(delay, task);
    }

    /// Restores the received `units` of `key` at the contacts closer to the key and the
    /// *k* closest contacts, except the senders `from`, without acknowledgement, if this
    /// node knows a closer node to the key (DHT-22).
    ///
    /// Nodes holding the revision pull nothing and stop the forwarding. A node that is no
    /// replica of the key drains the entry instead (DHT-24).
    fn forward(&mut self, key: KeyId, units: &Units, from: &BTreeSet<NodeId>) {
        let k = self.config.redundancy;
        let targets: Vec<Ipv6Addr> = match &self.overlay {
            Some(overlay) if overlay.next_hop(&key).is_none() => {
                tracing::debug!(%key, "Not forwarding received elements: no closer node known");
                return;
            }
            // it drains the entry instead (DHT-24)
            Some(overlay) if !overlay.is_replica(&key, k) => return,
            Some(overlay) => overlay
                .forward_targets(&key, k)
                .into_iter()
                .filter(|contact| !from.contains(&contact.id))
                .map(|contact| contact.address)
                .collect(),
            None => return,
        };
        tracing::debug!(%key, ?targets, "Forwarding received elements");
        for target in targets {
            self.restore(target, key, units);
        }
    }

    /// Sends a one-way digest of the `units` of `key` to the replica `to` (DHT-15).
    ///
    /// The replica pulls the values it needs ([Dht::pull]).
    fn restore(&mut self, to: Ipv6Addr, key: KeyId, units: &Units) {
        for request in self.restores(key, units, false, true) {
            if let Err(e) = self.transport.notify(to, request) {
                tracing::warn!(%to, %key, error = %e, "Restore failed");
            }
        }
    }

    /// Sends the values of `key` to `to` and waits for its acknowledgement, repeating it
    /// with backoff (DHT-13); the hand-off of a draining entry if `handoff` (DHT-24).
    fn restore_acknowledged(&mut self, to: Ipv6Addr, key: KeyId, handoff: bool) {
        let chunks = self.restores(key, &Units::All, true, false);
        self.request_restores(to, key, chunks, RESTORE_ATTEMPTS, handoff);
    }

    /// Sends the acknowledged Restores `chunks` of `key` to `to` one after another, each
    /// with up to `attempts` attempts.
    fn request_restores(
        &mut self,
        to: Ipv6Addr,
        key: KeyId,
        chunks: Vec<Body>,
        attempts: u32,
        handoff: bool,
    ) {
        let mut chunks: VecDeque<Body> = chunks.into();
        let attempt = Attempt {
            to,
            key,
            number: 0,
            of: attempts,
            handoff,
        };
        match chunks.pop_front() {
            Some(first) => self.request_restore(attempt, first, chunks),
            None => self.restore_failed(attempt),
        }
    }

    /// Sends one attempt of one chunk of an acknowledged Restore; the `remaining` follow
    /// one by one.
    ///
    /// The attempt waits `jitter(RESTORE_RETRY × 2^attempt)` plus the churn delay
    /// (DHT-23) for the acknowledgement.
    fn request_restore(&mut self, attempt: Attempt, chunk: Body, remaining: VecDeque<Body>) {
        let backoff = RESTORE_RETRY * 2u32.saturating_pow(attempt.number);
        let wait = jitter(&mut self.rng, backoff) + self.churn.delay(self.now);
        let purpose = Purpose::Restore {
            to: attempt.to,
            key: attempt.key,
            chunk: chunk.clone(),
            attempt: attempt.number,
            attempts: attempt.of,
            handoff: attempt.handoff,
            remaining,
        };
        if let Err(e) = self
            .transport
            .request_within(attempt.to, chunk, wait, purpose, self.now)
        {
            tracing::debug!(to = %attempt.to, key = %attempt.key, error = %e, "Restore failed");
            self.restore_failed(attempt);
        }
    }

    /// The acknowledgement of a Restore arrived, or none in time.
    fn restore_acknowledged_done(
        &mut self,
        attempt: Attempt,
        chunk: Body,
        mut remaining: VecDeque<Body>,
        result: Result<Body, RpcFailure>,
    ) {
        let Attempt { to, key, .. } = attempt;
        match result {
            Ok(Body::Restored) => match remaining.pop_front() {
                Some(next) => self.request_restore(
                    Attempt {
                        number: 0,
                        ..attempt
                    },
                    next,
                    remaining,
                ),
                None if attempt.handoff => self.handed_off(key, to),
                None => {}
            },
            Err(RpcFailure::Timeout) if attempt.number + 1 < attempt.of => {
                let next = Attempt {
                    number: attempt.number + 1,
                    ..attempt
                };
                self.request_restore(next, chunk, remaining);
            }
            Ok(other) => {
                tracing::debug!(%to, %key, ?other, "Unexpected response to a restore");
                self.restore_failed(attempt);
            }
            Err(e) => {
                tracing::debug!(%to, %key, attempts = attempt.number + 1, error = %e, "Restore failed");
                self.restore_failed(attempt);
            }
        }
    }

    /// An acknowledged Restore failed for good: a draining entry falls back to periodic
    /// restores that confirm the hand-off (DHT-24).
    fn restore_failed(&mut self, attempt: Attempt) {
        if attempt.handoff
            && let Some(draining) = self.draining.get_mut(&attempt.key)
            && draining.to == attempt.to
        {
            draining.fallback = true;
        }
    }

    /// `to` confirmed that it holds the draining entry `key` (DHT-24): this node is a
    /// replica of it, or the entry is dislodged.
    ///
    /// Only the target of the hand-off confirms it; with periodic restores, the closest
    /// replica does.
    fn handed_off(&mut self, key: KeyId, to: Ipv6Addr) {
        if !self
            .draining
            .get(&key)
            .is_some_and(|draining| draining.fallback || draining.to == to)
        {
            return;
        }
        self.draining.remove(&key);
        tracing::debug!(%key, %to, "Handed off an entry");
        let k = self.config.redundancy;
        if self
            .overlay
            .as_ref()
            .is_some_and(|overlay| !overlay.is_replica(&key, k))
        {
            self.dislodged.insert(key);
        }
    }

    /// Drops the draining state of the entries this node doesn't hold anymore or is root
    /// of again, and of dislodged entries this node is a replica of again (DHT-24).
    fn settle_draining(&mut self) {
        let (store, overlay, now) = (&self.store, self.overlay.as_ref(), self.now);
        let k = self.config.redundancy;
        let held = |key: &KeyId| store.get(key, now).is_some();
        let replica = |key: &KeyId| overlay.is_none_or(|overlay| overlay.is_replica(key, k));
        self.draining.retain(|key, draining| {
            held(key)
                && overlay.is_some_and(|overlay| !overlay.is_root(key))
                && (draining.kind == Drain::HandOff || !replica(key))
        });
        self.dislodged.retain(|key| held(key) && !replica(key));
    }

    /// Sends the acknowledgement a Restore asked for.
    fn acknowledge(&mut self, acknowledge: Acknowledge) {
        self.send(
            acknowledge.to,
            &Message::new(acknowledge.nonce, Body::Restored),
        );
    }

    /// The Restores carrying the `units` of `key`, one per datagram: a digest, or the
    /// values unless `digest`.
    ///
    /// Empty without kirad or without a live entry.
    fn restores(&self, key: KeyId, units: &Units, acknowledge: bool, digest: bool) -> Vec<Body> {
        let Some(origin) = self.origin() else {
            return Vec::new();
        };
        let Some(entry) = self.store.restore_entry(&key, units, digest, self.now) else {
            return Vec::new();
        };
        let (entry_type, units) = wire_units(entry);
        chunks(units)
            .into_iter()
            .map(|chunk| {
                Body::Restore(RestoreReq {
                    origin,
                    key,
                    entry_type,
                    acknowledge,
                    units: List(chunk),
                })
            })
            .collect()
    }

    /// Pulls the `needed` units of `key` from `from`, the sender of a Restore, and merges
    /// them (DHT-15).
    ///
    /// A response holds as many units as fit into one datagram, so the remaining pairs are
    /// pulled again as long as some arrive ([Dht::pull_done]).
    fn pull(&mut self, from: Origin, key: KeyId, needed: Units, acknowledge: Option<Acknowledge>) {
        let Some(origin) = self.origin() else {
            return;
        };
        let request = Body::Pull(PullReq {
            origin,
            key,
            needed: PullReq::wire_needed(needed.clone()),
        });
        let purpose = Purpose::Pull {
            from,
            key,
            needed,
            acknowledge,
        };
        if let Err(e) =
            self.transport
                .request(from.address, request, REQUEST_ATTEMPTS, purpose, self.now)
        {
            tracing::debug!(to = %from.address, %key, error = %e, "Pull failed");
        }
    }

    /// Merges the values of a Pull and pulls the remaining ones.
    ///
    /// The Restore the pull is for is acknowledged once all needed units arrived.
    fn pull_done(
        &mut self,
        from: Origin,
        key: KeyId,
        needed: Units,
        acknowledge: Option<Acknowledge>,
        result: Result<Body, RpcFailure>,
    ) {
        let response = match result {
            Ok(Body::Pulled(response)) => response,
            Ok(other) => {
                tracing::debug!(%key, ?other, "Pull not answered with values");
                return;
            }
            Err(e) => {
                tracing::debug!(to = %from.address, %key, error = %e, "Pull failed");
                return;
            }
        };
        let Some(entry) = restore_entry(response.entry_type, response.units.0) else {
            return;
        };
        let received: BTreeSet<String> = match &entry {
            RestoreEntry::Dictionary(pairs) => pairs.keys().cloned().collect(),
            RestoreEntry::Single(_) | RestoreEntry::Array(_) => BTreeSet::new(),
        };
        let authoritative = self.is_authoritative(&key, &from.id);
        self.store.restore(key, entry, authoritative, self.now);
        self.dislodged.remove(&key);
        let units = if received.is_empty() {
            Units::All
        } else {
            Units::Pairs(received.clone())
        };
        self.forward_received(from, key, &units);
        let complete = match needed {
            Units::Pairs(ids) if !received.is_empty() => {
                let remaining: BTreeSet<String> = ids.difference(&received).cloned().collect();
                let complete = remaining.is_empty();
                if !complete {
                    self.pull(from, key, Units::Pairs(remaining), acknowledge);
                }
                complete
            }
            // no progress ends the pull
            Units::Pairs(_) => false,
            // Single and Array entries are one unit
            Units::All => true,
        };
        if complete && let Some(acknowledge) = acknowledge {
            self.acknowledge(acknowledge);
        }
    }
}

impl Body {
    /// The request after one more overlay hop.
    fn with_hop(self) -> Self {
        match self {
            Self::Store(mut request) => {
                request.hops = request.hops.saturating_add(1);
                Self::Store(request)
            }
            Self::Fetch(mut request) => {
                request.hops = request.hops.saturating_add(1);
                Self::Fetch(request)
            }
            other => other,
        }
    }
}

/// Splits units into chunks that fit into one restore datagram.
fn chunks(units: Vec<WireUnit>) -> Vec<Vec<WireUnit>> {
    let mut chunks = vec![Vec::new()];
    let mut size = 0;
    for unit in units {
        // metadata, key and value with their length fields, generously
        let unit_size = 96
            + unit.key.0.as_ref().map_or(0, |key| key.0.len())
            + match &unit.value.0 {
                None => 0,
                Some(WireUnitValue::Bytes(value)) => value.0.len(),
                Some(WireUnitValue::Array(elements)) => elements
                    .0
                    .iter()
                    .map(|element| 6 + element.value.0.len())
                    .sum(),
            };
        let chunk = chunks.last_mut().expect("never empty");
        if !chunk.is_empty() && size + unit_size > RESTORE_BUDGET {
            chunks.push(Vec::new());
            size = 0;
        }
        size += unit_size;
        chunks.last_mut().expect("never empty").push(unit);
    }
    chunks.retain(|chunk| !chunk.is_empty());
    chunks
}

impl From<StoreError> for RpcError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Unsupported => Self::Unsupported,
            StoreError::Token => Self::Token,
            StoreError::Outdated { revision } => Self::Outdated { revision },
            StoreError::NotFound => Self::NotFound,
            StoreError::TooLarge => Self::TooLarge,
            StoreError::Invalid => Self::Invalid,
        }
    }
}
