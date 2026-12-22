//! The [DHT core](Dht):
//! Answers and forwards RPCs, runs the application operations and keeps entries
//! of the DHT replicated, as specified in `docs/dht-proto.md`:
//!
//! * `application`: the application interface (Section 6);
//! * `owner`: the data owner, running the application's operations (Sections 5.1 and 10);
//! * `publication`: routing by key, acceptance at the root and replication
//!   (Sections 9 to 11);
//! * `sync`: the sync exchange between holders (Section 12.1);
//! * `acked_sync`: syncs retried until acknowledged, of seedings and handovers;
//! * `seeding`, `forwarding`, `re_replication`: keeping entries at their replicas
//!   (Sections 12.2 to 12.4);
//! * `holding`: the holding state of entries, draining and handover (Sections 5.2
//!   and 13);
//! * `collect`: expiry and dislodgement (Section 15);
//! * `neighborhood_churn`: the neighborhood churn signal (Section 12.6).
//!
//! # Tasks
//!
//! The tasks of Section 16 and where they run. Reactive tasks run while their input is
//! handled; delayed ones wait in `scheduled` for a jittered delay plus the churn delay;
//! periodic ones run on jittered timers in [Dht::handle_timeout]. The transport retries
//! requests by [Config::key_routed_retry] (`request_key_routed`) or [Config::direct_retry]
//! (`request_direct`), Section 9.
//!
//! | Task | Kind | Entry point |
//! |---|---|---|
//! | Answer or forward `Publish` / `Fetch` | reactive | `route`, `publish_at_root`; `defer` while the root lacks an Array's base |
//! | Replication | reactive | `replicate`; received by `replicated` |
//! | Merge, pull, acknowledge | reactive | `synced`, `pulled`, `pull_done` |
//! | Seeding | delayed | `seed`, `Scheduled::Seed` |
//! | Forwarding | delayed | `forward_received`, `Scheduled::Forward` |
//! | Start draining, handover | reactive; sync delayed | `reestablish`, `Scheduled::Handover` |
//! | Confirm, end draining | reactive | `confirmed`, `reestablish` |
//! | Retry `Publish` / `Fetch`, acknowledged `Sync` / `Pull` | reactive | `Transport::handle_timeout` |
//! | Publish of the application | reactive | `application`, then the data owner's `Op` |
//! | Refresh | periodic | `keep_alive` |
//! | Re-replication, fallback | periodic | `re_replicate` |
//! | Expiry, dislodgement | periodic | `collect` |
//!
//! After every input and timeout, the H1 step (`reestablish`) lets every entry this
//! node is neither root nor replica of drain, so invariant H1 of Section 5.2 holds
//! between calls.
//!
//! # Continuations
//!
//! The core has no futures. Each pending RPC carries a `Purpose` that says what its
//! response or failure continues:
//!
//! * `Operation(key)`: the running operation of the data owner on the key, which is
//!   resumed with the response;
//! * `Pull`: merging the pulled units, pulling again while values arrive, and
//!   acknowledging the Sync that asked for them;
//! * `Sync`: the next Sync of a seeding or handover once acknowledged, another attempt
//!   on a timeout, and the confirmation of a handover at the end;
//! * `BasePull`: merging an Array the root pulled from a replica, and accepting the
//!   deferred publications once it holds their base or all pulls are done.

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

use acked_sync::AckedSync;
pub use config::{
    Config,
    RetryPolicy,
};
use holding::Holding;
use kira_r2kad::domain::{
    NodeId,
    bucket::DEFAULT_BUCKET_SIZE,
};
use rand::{
    RngExt as _,
    SeedableRng as _,
    rngs::StdRng,
};
use sync::Acknowledge;

use crate::{
    api::{
        Request,
        RequestId,
        Response,
    },
    key::KeyId,
    overlay::{
        ContactEvent,
        Node,
        Overlay,
    },
    rpc::{
        self,
        FetchReq,
        Origin,
        PublishReq,
    },
    store::{
        Sender,
        Store,
    },
    token::Secret,
    transport::{
        Received,
        RpcFailure,
        Transport,
    },
    units::Units,
    util::jitter,
};

mod acked_sync;
mod application;
mod collect;
mod config;
mod forwarding;
mod holding;
mod neighborhood_churn;
mod owner;
mod publication;
mod re_replication;
mod seeding;
mod sync;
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
    /// Until it reconnects, this node is the root of every key for its own operations.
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
    /// Pulling the `needed` units of `key` from `from`, the sender of a Sync, which is
    /// acknowledged once they are merged if it asked for it.
    Pull {
        from: Origin,
        key: KeyId,
        needed: Units,
        acknowledge: Option<Acknowledge>,
    },
    /// An attempt of an acknowledged sync.
    Sync(AckedSync),
    /// Pulling `key` from `from`, one of the replicas, for the publications deferred while
    /// this node, the root, lacks the base of an element ([publication::Deferral]).
    BasePull {
        from: Origin,
        key: KeyId,
        generation: u64,
    },
}

/// A reactive direct message held back before its first send: a jittered delay plus the
/// churn delay, so that it doesn't cascade while the network converges.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scheduled {
    /// Seeding `key` at the new contact `to`.
    Seed { to: Ipv6Addr, key: KeyId },
    /// The first handover of the draining entry `key`, unless it restarted after
    /// `generation`.
    Handover { key: KeyId, generation: u64 },
    /// A one-way Sync of the `units` of `key` this node received from the nodes `from`
    /// at its closer contacts.
    Forward {
        key: KeyId,
        units: Units,
        from: BTreeSet<NodeId>,
    },
}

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
    /// Empty while not connected to kirad: this node is then root of every key.
    overlay: Overlay,
    /// The entries this node owns.
    owned: owner::Owned,
    /// Application operations per key.
    operations: owner::Operations,
    /// Answers to application operations.
    responses: VecDeque<(RequestId, Response)>,
    next_collect: Instant,
    next_re_replication: Instant,
    /// How much the closest contacts change.
    neighborhood_churn: neighborhood_churn::NeighborhoodChurn,
    /// Tasks triggered by events and when they are due.
    scheduled: Vec<(Instant, Scheduled)>,
    /// The stored holding state of entries: draining or dislodged.
    holding: BTreeMap<KeyId, Holding>,
    /// Handover Syncs sent so far, numbering them.
    handovers: u64,
    /// Publications this node, the root, accepts once it pulled the base they change.
    deferred: BTreeMap<KeyId, publication::Deferral>,
    /// Deferrals so far, numbering them.
    deferrals: u64,
}

/// A request routed by key, hop by hop: answered by the root or, for a Fetch, by the
/// first holder on the way.
#[derive(Debug, Clone)]
enum KeyRouted {
    Publish(PublishReq),
    Fetch(FetchReq),
}

impl KeyRouted {
    fn key(&self) -> KeyId {
        match self {
            Self::Publish(request) => request.key,
            Self::Fetch(request) => request.key,
        }
    }

    fn origin(&self) -> Origin {
        match self {
            Self::Publish(request) => request.origin,
            Self::Fetch(request) => request.origin,
        }
    }

    fn hops(&self) -> u8 {
        match self {
            Self::Publish(request) => request.hops,
            Self::Fetch(request) => request.hops,
        }
    }

    /// The request after one more overlay hop.
    fn with_hop(mut self) -> Self {
        let hops = match &mut self {
            Self::Publish(request) => &mut request.hops,
            Self::Fetch(request) => &mut request.hops,
        };
        *hops = hops.saturating_add(1);
        self
    }
}

impl From<KeyRouted> for rpc::Request {
    fn from(request: KeyRouted) -> Self {
        match request {
            KeyRouted::Publish(request) => Self::Publish(request),
            KeyRouted::Fetch(request) => Self::Fetch(request),
        }
    }
}

/// How a key-based routed request continues at this node.
enum Routed {
    /// Answered here.
    Answer(rpc::Response),
    /// Forwarded to the next hop.
    Forward(Ipv6Addr, KeyRouted),
    /// A Publish this node, the root, accepts once it holds the base of the element it
    /// changes ([Dht::defer]).
    Defer(PublishReq),
}

impl Dht {
    /// Creates a new DHT core at the time `now`.
    ///
    /// It's not connected to kirad until [KiraEvent::Connected].
    /// `seed` seeds the randomness of the core, e.g. nonces and jitter.
    pub fn new(config: Config, secret: Secret, seed: u64, now: Instant) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let transport = Transport::new(rng.random());
        let next_collect = now + jitter(&mut rng, config.collect_interval);
        // entries are synced at most once per interval, so check more often
        let next_re_replication = now + jitter(&mut rng, config.restore_interval / 2);
        Self {
            transport,
            store: Store::new(config.max_value_size),
            overlay: Overlay::disconnected(),
            owned: owner::Owned::default(),
            operations: owner::Operations::default(),
            responses: VecDeque::new(),
            next_collect,
            next_re_replication,
            neighborhood_churn: neighborhood_churn::NeighborhoodChurn::new(&config, now),
            scheduled: Vec::new(),
            holding: BTreeMap::new(),
            handovers: 0,
            deferred: BTreeMap::new(),
            deferrals: 0,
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
        self.reestablish_h1();
    }

    /// Re-establishes H1 after an input or timer that didn't change the overlay view.
    fn reestablish_h1(&mut self) {
        self.reestablish(&BTreeSet::new());
        debug_assert!(
            self.holding_consistent(),
            "an entry of no replica neither drains nor was confirmed"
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
        if self.next_re_replication <= now {
            self.re_replicate();
            self.next_re_replication =
                now + jitter(&mut self.rng, self.config.restore_interval / 2);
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
        self.reestablish_h1();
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
            Some(self.next_re_replication),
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

    /// This node as origin of requests.
    ///
    /// [`None`] while not connected to kirad.
    fn origin(&self) -> Option<Origin> {
        self.overlay.local().map(|node| Origin {
            id: node.id,
            address: node.address,
        })
    }

    /// Applies a notification of kirad.
    ///
    /// What this node was root of before the event decides which entries it seeds at an
    /// appearing contact and which handovers carry values.
    fn kira(&mut self, event: KiraEvent) {
        let was_root = self.roots();
        let appeared = match event {
            KiraEvent::Connected(node) => {
                self.overlay = Overlay::new(node);
                tracing::info!(
                    node_id = %self.overlay.local().expect("connected").id,
                    bucket_size = self.bucket_size(),
                    k = self.redundancy(),
                    "Joined the overlay"
                );
                None
            }
            KiraEvent::Disconnected => {
                tracing::info!("Left the overlay");
                self.overlay = Overlay::disconnected();
                None
            }
            KiraEvent::Contact(event) => {
                if let Some(rank) = self.changed_rank(&event) {
                    // logged beyond the observed contacts, to evaluate other neighborhoods
                    tracing::debug!(rank, "Contact change among the closest contacts");
                    if rank < neighborhood_churn::NeighborhoodChurn::observed(self.bucket_size()) {
                        self.neighborhood_churn.record(self.now);
                    }
                }
                self.overlay.apply(event).cloned()
            }
        };
        if let Some(contact) = appeared {
            self.seed(&contact, &was_root);
        }
        self.reestablish(&was_root);
    }

    /// The neighborhood churn signal, from 0 to 1.
    fn neighborhood_churn_signal(&self) -> f64 {
        self.neighborhood_churn.signal(self.now, self.redundancy())
    }

    /// The bucket size kirad reports; its default while not connected.
    fn bucket_size(&self) -> usize {
        self.overlay
            .local()
            .map_or(DEFAULT_BUCKET_SIZE, |node| node.bucket_size.max(1))
    }

    /// The redundancy factor *k*: configured, or derived from kirad's bucket size.
    fn redundancy(&self) -> usize {
        self.config
            .redundancy
            .unwrap_or_else(|| Config::redundancy_for(self.bucket_size()))
            .max(1)
    }

    /// The churn delay: [Config::max_churn_delay] scaled by the neighborhood churn signal.
    fn churn_delay(&self) -> Duration {
        self.config
            .max_churn_delay
            .mul_f64(self.neighborhood_churn_signal())
    }

    /// Runs `task` after `base` plus the churn delay; right away if both are zero.
    fn schedule(&mut self, base: Duration, task: Scheduled) {
        let delay = base + self.churn_delay();
        if delay.is_zero() {
            self.run_scheduled(task);
        } else {
            self.scheduled.push((self.now + delay, task));
        }
    }

    /// Runs a scheduled task.
    fn run_scheduled(&mut self, task: Scheduled) {
        match task {
            Scheduled::Seed { to, key } => self.run_seed(to, key),
            Scheduled::Forward { key, units, from } => self.forward(key, &units, &from),
            Scheduled::Handover { key, generation } => self.run_handover(key, generation),
        }
    }

    /// The rank among this node's closest contacts of the contact whose validity `event`
    /// changes; of the closer one if it replaces a contact.
    ///
    /// Notifications of contacts that stay valid or invalid change nothing.
    fn changed_rank(&self, event: &ContactEvent) -> Option<usize> {
        let overlay = &self.overlay;
        let local = overlay.local()?.id;
        let rank = |id: &NodeId| (id != &local).then(|| overlay.closer_than(&local, id));
        let leaves = |id: &NodeId| overlay.contains(id).then(|| rank(id)).flatten();
        let joins = |id: &NodeId| (!overlay.contains(id)).then(|| rank(id)).flatten();
        match event {
            ContactEvent::Valid(contact) => joins(&contact.id),
            ContactEvent::Invalid(contact) | ContactEvent::Removed(contact) => leaves(&contact.id),
            ContactEvent::Replaced { old, new } => {
                let joined = new.valid.then(|| joins(&new.id)).flatten();
                [leaves(&old.id), joined].into_iter().flatten().min()
            }
        }
    }

    /// Handles a datagram from another DHT module.
    fn receive(&mut self, datagram: &[u8]) {
        let (nonce, request) = match self.transport.receive(datagram) {
            None => return,
            Some(Received::Response(purpose, response)) => {
                return self.rpc_done(purpose, Ok(response));
            }
            Some(Received::Request(nonce, request)) => (nonce, request),
        };

        match request {
            rpc::Request::Publish(request) => {
                self.receive_routed(nonce, KeyRouted::Publish(request))
            }
            rpc::Request::Fetch(request) => self.receive_routed(nonce, KeyRouted::Fetch(request)),
            rpc::Request::Replicate(request) => self.replicated(request),
            rpc::Request::Sync(request) => {
                let acknowledge = request.acknowledge.then_some(Acknowledge {
                    to: request.origin.address,
                    nonce,
                });
                self.synced(request, acknowledge);
            }
            rpc::Request::Pull(request) => {
                let to = request.origin.address;
                let response = self.pulled(request);
                self.respond_to(to, nonce, response);
            }
        }
    }

    /// Sends a request routed by key, retrying by [Config::key_routed_retry].
    ///
    /// Repeating is safe: the root accepts the same revision and value again, and answers
    /// a repeated delete with `Outdated`, which is retried with a revision above the root's.
    fn request_key_routed(
        &mut self,
        to: Ipv6Addr,
        request: rpc::Request,
        purpose: Purpose,
    ) -> Result<(), RpcFailure> {
        let policy = self.config.key_routed_retry;
        self.transport
            .request(to, request, policy, purpose, self.now)
    }

    /// Sends a request to another holder, retrying by [Config::direct_retry].
    fn request_direct(
        &mut self,
        to: Ipv6Addr,
        request: rpc::Request,
        purpose: Purpose,
    ) -> Result<(), RpcFailure> {
        let policy = self.config.direct_retry;
        self.transport
            .request(to, request, policy, purpose, self.now)
    }

    /// Answers a key-based routed request here or forwards it to the next hop; the
    /// response goes straight to its origin.
    fn receive_routed(&mut self, nonce: u64, request: KeyRouted) {
        let origin = request.origin();
        match self.route(request) {
            Routed::Answer(response) => self.respond_to(origin.address, nonce, response),
            Routed::Forward(next_hop, request) => {
                if let Err(e) = self.transport.forward(next_hop, nonce, request.into()) {
                    tracing::debug!(to = %next_hop, error = %e, "Forwarding failed");
                }
            }
            Routed::Defer(request) => self.defer(request, Some(nonce)),
        }
    }

    /// Sends the `response` to the request `nonce` to `to`; best effort.
    fn respond_to(&mut self, to: Ipv6Addr, nonce: u64, response: rpc::Response) {
        if let Err(e) = self.transport.respond(to, nonce, response) {
            tracing::debug!(%to, error = %e, "Responding failed");
        }
    }

    /// Continues what a pending RPC was sent for with its response or failure.
    fn rpc_done(&mut self, purpose: Purpose, result: Result<rpc::Response, RpcFailure>) {
        match purpose {
            Purpose::Operation(key) => self.resume_operation(key, result.map_err(Into::into)),
            Purpose::Pull {
                from,
                key,
                needed,
                acknowledge,
            } => self.pull_done(from, key, needed, acknowledge, result),
            Purpose::Sync(sync) => self.sync_attempt_done(sync, result),
            Purpose::BasePull {
                from,
                key,
                generation,
            } => self.base_pulled(from, key, generation, result),
        }
    }

    /// Who `sender` is for `key` from this node's view.
    fn sender(&self, key: &KeyId, sender: &NodeId) -> Sender {
        if self.overlay.is_authoritative(key, sender) {
            Sender::Authoritative
        } else {
            Sender::Peer
        }
    }
}
