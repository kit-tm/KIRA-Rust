//! The DHT core: Answers and forwards RPCs, runs the application operations and keeps
//! the entries replicated.
//!
//! The core is single-threaded: [Dht::run] is one future that multiplexes the
//! application requests, incoming datagrams, notifications of kirad and timers.
//! Operations waiting for responses run as futures within it and share the state via `Rc`.

use std::{
    cell::RefCell,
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
        RestoreReq,
        RestoreRsp,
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

/// Attempts of a digest restore without a response.
const RESTORE_ATTEMPTS: usize = 3;

/// Budget for the units of one restore datagram, below [MAX_DATAGRAM](crate::rpc::MAX_DATAGRAM).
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
                if let Some(response) = self.restored(request) {
                    let (to, body) = response;
                    if let Err(e) = self.transport.send(to, &Message::new(nonce, body)) {
                        tracing::debug!(error = %e, "Sending failed");
                    }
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

    /// Merges a Restore.
    ///
    /// Returns the response to a digest.
    fn restored(&self, request: RestoreReq) -> Option<(Ipv6Addr, Body)> {
        let digest = request.is_digest();
        let authoritative = self
            .overlay
            .borrow()
            .as_ref()
            .is_some_and(|overlay| overlay.is_authoritative(&request.key, &request.origin.id));
        let needed = restore_entry(request.entry_type, request.units.0).and_then(|entry| {
            self.store
                .borrow_mut()
                .restore(request.key, entry, authoritative, Instant::now())
        });
        let origin = self.origin()?;
        digest.then(|| {
            (
                request.origin.address,
                Body::RestoreRsp(RestoreRsp {
                    origin,
                    key: request.key,
                    needed: RestoreRsp::wire_needed(needed),
                }),
            )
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
    fn replicate_refresh(self: &Rc<Self>, key: KeyId, units: Units) {
        let replicas = self.other_replicas(&key);
        if replicas.is_empty() {
            return;
        }
        self.store.borrow_mut().mark_restored(&key, Instant::now());
        for replica in replicas {
            self.spawn(self.clone().restore(replica, key, units.clone(), true));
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

    /// Restores the `units` of `key` at the replica `to`.
    ///
    /// A digest is answered with the units the replica needs, which are then sent in full.
    async fn restore(self: Rc<Self>, to: Ipv6Addr, key: KeyId, units: Units, digest: bool) {
        let Some(origin) = self.origin() else {
            return;
        };
        let restore_entry = |units: &Units, digest| {
            self.store
                .borrow()
                .restore_entry(&key, units, digest, Instant::now())
        };
        let Some(entry) = restore_entry(&units, digest) else {
            return;
        };
        if !digest {
            self.send_full(to, origin, key, entry);
            return;
        }

        let (entry_type, units) = wire_units(entry);
        for chunk in chunks(units) {
            let request = Body::Restore(RestoreReq {
                origin,
                key,
                entry_type,
                units: List(chunk),
            });
            let needed = match self.request_retrying(to, request).await {
                Ok(Body::RestoreRsp(response)) => response.needed(),
                Ok(other) => {
                    tracing::debug!(?other, "Unexpected response to a restore");
                    continue;
                }
                Err(e) => {
                    tracing::debug!(%to, error = %e, "Restore failed");
                    return;
                }
            };
            if let Some(full) = needed.and_then(|needed| restore_entry(&needed, false)) {
                self.send_full(to, origin, key, full);
            }
        }
    }

    /// Sends a request, repeating it after timeouts.
    ///
    /// A contact may be valid before its DHT module or its path is up, e.g. right after it
    /// (re)started, so restores to it are retried for a while.
    async fn request_retrying(&self, to: Ipv6Addr, request: Body) -> Result<Body, RpcFailure> {
        let mut attempt = 1;
        loop {
            match self.transport.request(to, request.clone()).await {
                Err(RpcFailure::Timeout) if attempt < RESTORE_ATTEMPTS => {
                    tokio::time::sleep(jitter(self.config.rpc_timeout)).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Sends full restores of `entry`, fire-and-forget.
    fn send_full(&self, to: Ipv6Addr, origin: Origin, key: KeyId, entry: RestoreEntry) {
        let (entry_type, units) = wire_units(entry);
        for chunk in chunks(units) {
            let request = Body::Restore(RestoreReq {
                origin,
                key,
                entry_type,
                units: List(chunk),
            });
            if let Err(e) = self.transport.notify(to, request) {
                tracing::warn!(%to, %key, error = %e, "Restore failed");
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
