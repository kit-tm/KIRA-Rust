//! The DHT core: Answers and forwards RPCs, runs the application operations and keeps
//! the entries replicated.
//!
//! The core is single-threaded: [Dht::run] is one future that multiplexes the
//! application requests, incoming datagrams, notifications of kirad and timers.
//! Operations waiting for responses run as futures within it and share the state via `Rc`.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    net::Ipv6Addr,
    pin::Pin,
    rc::Rc,
};

use futures::{
    Stream,
    StreamExt,
    stream::FuturesUnordered,
};
use kira_northbound::client::{
    ContactEvent,
    Node,
};
use kira_r2kad::domain::NodeId;
use tokio::time::Instant;

use crate::{
    api::{
        DhtReceiver,
        EntryType,
    },
    config::{
        Config,
        jitter,
    },
    key::KeyId,
    overlay::Overlay,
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
        Link,
        RpcFailure,
        Transport,
    },
};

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

/// A task of the core, e.g. an operation waiting for responses.
type Task = Pin<Box<dyn Future<Output = ()>>>;

/// Attempts of a Pull or an acknowledged Restore without a response.
const REQUEST_ATTEMPTS: usize = 3;

/// Budget for the units of one Restore or Pulled datagram, below
/// [MAX_DATAGRAM](crate::rpc::MAX_DATAGRAM).
const RESTORE_BUDGET: usize = 48 * 1024;

/// The DHT core of this node.
pub struct Dht {
    inner: Rc<Inner>,
}

/// State shared by the tasks of the core.
struct Inner {
    config: Config,
    secret: Secret,
    transport: Transport,
    store: RefCell<Store>,
    /// [`None`] while not connected to kirad.
    overlay: RefCell<Option<Overlay>>,
    /// The entries this node owns.
    owned: RefCell<owner::Owned>,
    /// Application operations waiting per key.
    queues: RefCell<owner::Queues>,
    /// Tasks started by handlers, moved into the task set of [Dht::run].
    spawned: RefCell<Vec<Task>>,
}

impl Dht {
    /// Creates a new [Dht] instance.
    pub fn new(config: Config, secret: Secret, link: impl Link + 'static) -> Self {
        Self {
            inner: Rc::new(Inner {
                transport: Transport::new(link, config.rpc_timeout),
                store: RefCell::new(Store::new(config.max_value_size)),
                overlay: RefCell::new(None),
                owned: RefCell::default(),
                queues: RefCell::default(),
                spawned: RefCell::new(Vec::new()),
                config,
                secret,
            }),
        }
    }

    /// Runs the core until the application requests end.
    ///
    /// - `requests`: Requests from applications to the DHT.
    /// - `datagrams`: Datagrams received from other DHT modules.
    /// - `kira`: What kirad tells about this node and its contacts.
    pub async fn run(
        self,
        mut requests: DhtReceiver,
        datagrams: impl Stream<Item = Vec<u8>>,
        kira: impl Stream<Item = KiraEvent>,
    ) {
        let inner = self.inner;
        let mut datagrams = std::pin::pin!(datagrams);
        let mut kira = std::pin::pin!(kira);
        let mut tasks = FuturesUnordered::<Task>::new();
        let config = inner.config.clone();
        let mut next_collect = Instant::now() + jitter(config.collect_interval);
        // entries are restored at most once per interval, so check more often
        let mut next_restore = Instant::now() + jitter(config.restore_interval / 2);
        loop {
            let next_keep_alive = inner.next_keep_alive();
            tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => inner.application(request),
                    None => return,
                },
                Some(datagram) = datagrams.next() => inner.receive(&datagram),
                Some(event) = kira.next() => inner.kira(event),
                Some(()) = tasks.next(), if !tasks.is_empty() => {}
                () = tokio::time::sleep_until(next_collect) => {
                    inner.collect();
                    next_collect = Instant::now() + jitter(config.collect_interval);
                }
                () = tokio::time::sleep_until(next_restore) => {
                    inner.periodic_restore();
                    next_restore = Instant::now() + jitter(config.restore_interval / 2);
                }
                () = sleep_until_some(next_keep_alive), if next_keep_alive.is_some() => {
                    inner.keep_alive();
                }
            }
            tasks.extend(inner.spawned.take());
        }
    }
}

/// How a key-based routed request continues at this node.
enum Routed {
    /// Answered here.
    Answer(Body),
    /// Forwarded to the next hop.
    Forward(Ipv6Addr, Body),
    /// Not connected to kirad: This node doesn't know the overlay, so it doesn't answer
    /// requests of other nodes.
    Drop,
}

impl Inner {
    fn spawn(&self, task: impl Future<Output = ()> + 'static) {
        self.spawned.borrow_mut().push(Box::pin(task));
    }

    /// This node as origin of requests; `None` while not connected to kirad.
    fn origin(&self) -> Option<Origin> {
        self.overlay.borrow().as_ref().map(|overlay| Origin {
            id: overlay.local().id,
            address: overlay.local().address,
        })
    }

    /// Applies a notification of kirad.
    fn kira(self: &Rc<Self>, event: KiraEvent) {
        let appeared = {
            let mut overlay = self.overlay.borrow_mut();
            match event {
                KiraEvent::Connected(node) => {
                    tracing::info!(node_id = %node.id, "Joined the overlay");
                    *overlay = Some(Overlay::new(node));
                    None
                }
                KiraEvent::Disconnected => {
                    tracing::info!("Left the overlay");
                    *overlay = None;
                    None
                }
                KiraEvent::Contact(event) => overlay
                    .as_mut()
                    .and_then(|overlay| overlay.apply(event).cloned()),
            }
        };
        if let Some(contact) = appeared {
            self.contact_appeared(&contact);
        }
    }

    /// Handles a datagram from another DHT module.
    fn receive(self: &Rc<Self>, datagram: &[u8]) {
        let Some(message) = self.transport.receive(datagram) else {
            return;
        };
        let nonce = message.nonce;
        match message.body {
            body @ (Body::Store(_) | Body::Fetch(_)) => {
                let origin = match &body {
                    Body::Store(request) => request.origin,
                    Body::Fetch(request) => request.origin,
                    _ => unreachable!(),
                };
                let message = match self.route(body) {
                    Routed::Answer(body) => (origin.address, Message::new(nonce, body)),
                    // the response goes straight to the origin
                    Routed::Forward(next_hop, body) => (next_hop, Message::new(nonce, body)),
                    Routed::Drop => return,
                };
                if let Err(e) = self.transport.send(message.0, &message.1) {
                    tracing::debug!(error = %e, "Sending failed");
                }
            }
            Body::StoreDirect(request) => self.stored_direct(request),
            Body::Restore(request) => {
                let acknowledge = request.acknowledge.then_some(request.origin.address);
                self.restored(request);
                if let Some(to) = acknowledge
                    && let Err(e) = self
                        .transport
                        .send(to, &Message::new(nonce, Body::Restored))
                {
                    tracing::debug!(error = %e, "Sending failed");
                }
            }
            Body::Pull(request) => {
                let to = request.origin.address;
                let body = self.pulled(request);
                if let Err(e) = self.transport.send(to, &Message::new(nonce, body)) {
                    tracing::debug!(error = %e, "Sending failed");
                }
            }
            // responses are taken by the transport
            _ => {}
        }
    }

    /// Answers a Store or Fetch here or forwards it to the next hop.
    fn route(self: &Rc<Self>, body: Body) -> Routed {
        let (key, hops) = match &body {
            Body::Store(request) => (request.key, request.hops),
            Body::Fetch(request) => (request.key, request.hops),
            _ => return Routed::Answer(Body::Error(RpcError::Invalid)),
        };
        let next_hop = {
            let overlay = self.overlay.borrow();
            let Some(overlay) = overlay.as_ref() else {
                return Routed::Drop;
            };
            // every node on the path answers a Fetch or Stat if it holds a live entry as
            // replica (DHT-6); a dislodged entry may be outdated, so it isn't used (DHT-17)
            if let Body::Fetch(request) = &body
                && overlay.is_replica(&key, self.config.redundancy)
                && self.store.borrow().get(&key, Instant::now()).is_some()
            {
                return Routed::Answer(self.fetched(request));
            }
            overlay.next_hop(&key).map(|contact| contact.address)
        };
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
    fn answer_at_root(self: &Rc<Self>, body: Body) -> Body {
        match body {
            Body::Store(request) => self.store_at_root(request),
            Body::Fetch(request) => self.fetched(&request),
            _ => Body::Error(RpcError::Invalid),
        }
    }

    /// Validates and applies a Store at the root and replicates the
    /// result to the other replicas.
    fn store_at_root(self: &Rc<Self>, request: StoreReq) -> Body {
        let target = match Target::new(request.entry_type.into(), request.selector.clone().into()) {
            Ok(target) => target,
            Err(e) => return Body::Error(e.into()),
        };
        let units = match &target {
            Target::Pair(id) => Units::Pairs([id.clone()].into()),
            _ => Units::All,
        };
        let refresh = matches!(request.mode, crate::rpc::WireStoreMode::Refresh);
        let result = self.store.borrow_mut().store(
            StoreRequest {
                key: request.key,
                target,
                revision: request.revision,
                lifetime: request.lifetime.into(),
                token: request.token,
                mode: StoreMode::from(request.mode.clone()),
            },
            self.config.max_lifetime,
            Instant::now(),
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
        let store = self.store.borrow();
        let now = Instant::now();
        let entry_type = request.entry_type.0.map(EntryType::from);
        let selector: Option<crate::api::Selector> = request.selector.clone().into();
        let result = match &request.mode {
            FetchMode::Values => store
                .fetch(&request.key, entry_type, selector.as_ref(), now)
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
            FetchMode::Stat(owner) => store
                .stat(&request.key, entry_type, selector.as_ref(), owner, now)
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
            .borrow()
            .as_ref()
            .is_some_and(|overlay| overlay.is_authoritative(key, sender))
    }

    /// Merges the digest of a Restore and pulls the values this node needs from its
    /// sender (DHT-15).
    fn restored(self: &Rc<Self>, request: RestoreReq) {
        let authoritative = self.is_authoritative(&request.key, &request.origin.id);
        let needed = restore_entry(request.entry_type, request.units.0).and_then(|entry| {
            self.store
                .borrow_mut()
                .restore(request.key, entry, authoritative, Instant::now())
        });
        if let Some(needed) = needed {
            self.spawn(self.clone().pull(request.origin, request.key, needed));
        }
    }

    /// Answers a Pull with the needed units of the entry, as many as fit into one
    /// datagram.
    fn pulled(&self, request: PullReq) -> Body {
        let key = request.key;
        let Some(needed) = request.needed() else {
            return Body::Error(RpcError::Invalid);
        };
        let Some(entry) = self
            .store
            .borrow()
            .restore_entry(&key, &needed, false, Instant::now())
        else {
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
        match self.overlay.borrow().as_ref() {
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
    fn relay(&self, request: StoreReq) {
        let replicas = self.other_replicas(&request.key);
        let Some(origin) = self.origin() else {
            return;
        };
        if replicas.is_empty() {
            return;
        }
        self.store
            .borrow_mut()
            .mark_restored(&request.key, Instant::now());
        let body = Body::StoreDirect(StoreReq { origin, ..request });
        for replica in replicas {
            if let Err(e) = self.transport.notify(replica, body.clone()) {
                tracing::warn!(to = %replica, error = %e, "Relaying a store failed");
            }
        }
    }

    /// Restores the refreshed `units` of `key` at the *k* closest contacts to it with a
    /// digest: replicas with the current revision only take the new lifetime (DHT-15).
    fn replicate_refresh(&self, key: KeyId, units: Units) {
        let replicas = self.other_replicas(&key);
        if replicas.is_empty() {
            return;
        }
        self.store.borrow_mut().mark_restored(&key, Instant::now());
        for replica in replicas {
            self.restore(replica, key, &units);
        }
    }

    /// Applies a Write or Delete relayed by the root (DHT-11).
    ///
    /// Authoritative if no valid contact is closer to the key than the sender (DHT-2);
    /// otherwise, e.g. while the overlay views differ, the rules of the root apply.
    fn stored_direct(&self, request: StoreReq) {
        let authoritative = self
            .overlay
            .borrow()
            .as_ref()
            .is_some_and(|overlay| overlay.is_authoritative(&request.key, &request.origin.id));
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
        let now = Instant::now();
        let mut store = self.store.borrow_mut();
        let result = if authoritative {
            store.store_authoritative(request, now)
        } else {
            store
                .store(request, self.config.max_lifetime, now)
                .map(|_| ())
        };
        if let Err(e) = result {
            tracing::debug!(%key, authoritative, error = ?e, "Relayed store not applied");
        }
    }

    /// Sends a one-way digest of the `units` of `key` to the replica `to` (DHT-15).
    ///
    /// The replica pulls the values it needs ([Inner::pull]).
    fn restore(&self, to: Ipv6Addr, key: KeyId, units: &Units) {
        for request in self.restores(key, units, false) {
            if let Err(e) = self.transport.notify(to, request) {
                tracing::warn!(%to, %key, error = %e, "Restore failed");
            }
        }
    }

    /// Sends a digest of `key` to `to` and waits for its acknowledgement, repeating it
    /// after timeouts (DHT-13).
    ///
    /// The replica pulls the values it needs ([Inner::pull]).
    async fn restore_acknowledged(self: Rc<Self>, to: Ipv6Addr, key: KeyId) {
        for request in self.restores(key, &Units::All, true) {
            match self.request_retrying(to, request).await {
                Ok(Body::Restored) => {}
                Ok(other) => {
                    tracing::debug!(%to, %key, ?other, "Unexpected response to a restore");
                    return;
                }
                Err(e) => {
                    tracing::debug!(%to, %key, error = %e, "Restore failed");
                    return;
                }
            }
        }
    }

    /// The Restores carrying a digest of the `units` of `key`, one per datagram.
    ///
    /// Empty without kirad or without a live entry.
    fn restores(&self, key: KeyId, units: &Units, acknowledge: bool) -> Vec<Body> {
        let Some(origin) = self.origin() else {
            return Vec::new();
        };
        let Some(entry) = self
            .store
            .borrow()
            .restore_entry(&key, units, true, Instant::now())
        else {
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
    /// pulled again as long as some arrive.
    async fn pull(self: Rc<Self>, from: Origin, key: KeyId, mut needed: Units) {
        loop {
            let Some(origin) = self.origin() else {
                return;
            };
            let request = Body::Pull(PullReq {
                origin,
                key,
                needed: PullReq::wire_needed(needed.clone()),
            });
            let response = match self.request_retrying(from.address, request).await {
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
            self.store
                .borrow_mut()
                .restore(key, entry, authoritative, Instant::now());
            needed = match needed {
                Units::Pairs(ids) if !received.is_empty() => {
                    let remaining: BTreeSet<String> = ids.difference(&received).cloned().collect();
                    if remaining.is_empty() {
                        return;
                    }
                    Units::Pairs(remaining)
                }
                // Single and Array entries are one unit; no progress ends the pull
                _ => return,
            };
        }
    }

    /// Sends a request, repeating it after timeouts.
    ///
    /// Datagrams may get lost on the way, and a new contact may be valid before its DHT
    /// module or its path is up, e.g. right after it (re)started.
    async fn request_retrying(&self, to: Ipv6Addr, request: Body) -> Result<Body, RpcFailure> {
        let mut attempt = 1;
        loop {
            match self.transport.request(to, request.clone()).await {
                Err(RpcFailure::Timeout) if attempt < REQUEST_ATTEMPTS => {
                    tokio::time::sleep(jitter(self.config.rpc_timeout)).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }
}

/// Sleeps until `deadline`.
///
/// Forever if `[None`].
async fn sleep_until_some(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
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
