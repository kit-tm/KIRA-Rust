//! The application operations and the behaviour of the data owner.

use std::{
    collections::{
        HashMap,
        VecDeque,
    },
    net::Ipv6Addr,
    rc::Rc,
    time::Duration,
};

use kira_r2kad::domain::NodeId;
use tokio::time::Instant;

use super::{
    Inner,
    Routed,
};
use crate::{
    api::{
        Delete,
        DhtRequest,
        Element,
        Entry,
        EntryType,
        Error,
        Get,
        LocalEntry,
        Metadata,
        Put,
        Role,
        Selector,
        Stat,
    },
    config::jitter,
    key::KeyId,
    rpc::{
        Body,
        FetchMode,
        FetchReq,
        Origin,
        RpcError,
        StoreReq,
        StoreRsp,
        WireOption,
    },
    store::StoreMode,
    transport::RpcFailure,
};

/// What this node knows about the entries it owns.
#[derive(Debug, Default)]
pub(super) struct Owned {
    /// Last revision used per key
    ///
    /// A revision is unknown after a restart.
    revisions: HashMap<KeyId, u64>,
    /// Elements to keep alive (DHT-20).
    keep_alive: HashMap<(KeyId, Option<Selector>), KeepAlive>,
}

/// An element this node keeps alive.
#[derive(Debug, Clone)]
struct KeepAlive {
    entry_type: EntryType,
    /// Stored again if the root lost the entry.
    value: Vec<u8>,
    /// Requested lifetime.
    lifetime: Duration,
    /// Time of the next refresh.
    due: Instant,
    /// A refresh is queued or running.
    refreshing: bool,
}

/// An operation on a key.
#[derive(Debug)]
pub(super) enum Operation {
    /// An application operation.
    Application(DhtRequest),
    /// Refresh of an element kept alive.
    Refresh(Option<Selector>),
}

/// Operations waiting per key, so they take effect in call order.
pub(super) type Queues = HashMap<KeyId, VecDeque<Operation>>;

impl Inner {
    /// Starts an application operation.
    ///
    /// Operations on the same key take effect in call order.
    pub(super) fn application(self: &Rc<Self>, request: DhtRequest) {
        let key = match &request {
            DhtRequest::Put { put, .. } => put.key,
            DhtRequest::Get { get, .. } => get.key,
            DhtRequest::Stat { stat, .. } => stat.key,
            DhtRequest::Delete { delete, .. } => delete.key,
            DhtRequest::DumpLocal { .. } => {
                let DhtRequest::DumpLocal { responder } = request else {
                    unreachable!()
                };
                drop(responder.send(Ok(self.dump_local())));
                return;
            }
        };
        self.enqueue(key, Operation::Application(request));
    }

    /// Queues an operation on `key` behind the earlier ones.
    fn enqueue(self: &Rc<Self>, key: KeyId, operation: Operation) {
        let mut queues = self.queues.borrow_mut();
        match queues.get_mut(&key) {
            Some(queue) => queue.push_back(operation),
            None => {
                queues.insert(key, VecDeque::from([operation]));
                self.spawn(self.clone().drain(key));
            }
        }
    }

    /// Runs the queued operations on `key` one after another.
    async fn drain(self: Rc<Self>, key: KeyId) {
        loop {
            let operation = {
                let mut queues = self.queues.borrow_mut();
                let queue = queues.get_mut(&key).expect("removed only here");
                match queue.pop_front() {
                    Some(operation) => operation,
                    None => {
                        queues.remove(&key);
                        return;
                    }
                }
            };
            let request = match operation {
                Operation::Application(request) => request,
                Operation::Refresh(selector) => {
                    self.refresh(key, selector).await;
                    continue;
                }
            };
            // a dropped responder means the caller doesn't wait for the answer anymore
            match request {
                DhtRequest::Put { put, responder } => drop(responder.send(self.put(put).await)),
                DhtRequest::Get { get, responder } => drop(responder.send(self.get(get).await)),
                DhtRequest::Stat { stat, responder } => drop(responder.send(self.stat(stat).await)),
                DhtRequest::Delete { delete, responder } => {
                    drop(responder.send(self.delete(delete).await))
                }
                DhtRequest::DumpLocal { .. } => unreachable!("not queued"),
            }
        }
    }

    /// APP-OP-1: stores the value at the root; returns the granted lifetime.
    async fn put(self: &Rc<Self>, put: Put) -> Result<Duration, Error> {
        if put.value.len() > self.config.max_value_size {
            return Err(Error::TooLarge);
        }
        let lifetime = put.lifetime.unwrap_or(self.config.default_lifetime);
        let stored = self
            .store_owned(
                put.key,
                put.entry_type,
                put.selector.clone(),
                StoreMode::Write(put.value.clone()),
                lifetime,
            )
            .await?;
        let granted = stored.lifetime.into();

        let mut owned = self.owned.borrow_mut();
        let element = (put.key, put.selector);
        if put.keep_alive {
            owned.keep_alive.insert(
                element,
                KeepAlive {
                    entry_type: put.entry_type,
                    value: put.value,
                    lifetime,
                    due: self.next_refresh(granted),
                    refreshing: false,
                },
            );
        } else {
            owned.keep_alive.remove(&element);
        }
        Ok(granted)
    }

    /// APP-OP-4: replaces the element or entry with a tombstone at the root; returns the
    /// remaining lifetime of the tombstone.
    async fn delete(self: &Rc<Self>, delete: Delete) -> Result<Duration, Error> {
        let Delete {
            key,
            entry_type,
            selector,
        } = delete;
        let stored = self
            .store_owned(
                key,
                entry_type,
                selector.clone(),
                StoreMode::Delete,
                Duration::ZERO,
            )
            .await?;
        // stop keeping the deleted elements alive
        self.owned
            .borrow_mut()
            .keep_alive
            .retain(|(kept, kept_selector), _| {
                *kept != key || (selector.is_some() && *kept_selector != selector)
            });
        Ok(stored.lifetime.into())
    }

    /// Time of the next refresh of an element with the granted lifetime: every keep-alive
    /// interval with jitter, but never later than half the granted lifetime (DHT-20).
    fn next_refresh(&self, granted: Duration) -> Instant {
        Instant::now() + jitter(self.config.keepalive_interval).min(granted / 2)
    }

    /// Time of the next refresh of an element kept alive.
    pub(super) fn next_keep_alive(&self) -> Option<Instant> {
        self.owned
            .borrow()
            .keep_alive
            .values()
            .filter(|kept| !kept.refreshing)
            .map(|kept| kept.due)
            .min()
    }

    /// Queues the refreshes that are due.
    pub(super) fn keep_alive(self: &Rc<Self>) {
        let now = Instant::now();
        let due: Vec<(KeyId, Option<Selector>)> = self
            .owned
            .borrow_mut()
            .keep_alive
            .iter_mut()
            .filter(|(_, kept)| !kept.refreshing && kept.due <= now)
            .map(|(element, kept)| {
                kept.refreshing = true;
                element.clone()
            })
            .collect();
        for (key, selector) in due {
            self.enqueue(key, Operation::Refresh(selector));
        }
    }

    /// Refreshes an element kept alive (DHT-20).
    ///
    /// If the root lost it, it's stored again. If the root answers `Conflict` or
    /// `PermissionDenied`, refreshing stops (APP-3); other failures are retried soon.
    async fn refresh(self: &Rc<Self>, key: KeyId, selector: Option<Selector>) {
        let element = (key, selector);
        let Some(kept) = self.owned.borrow().keep_alive.get(&element).cloned() else {
            // deleted or overwritten meanwhile
            return;
        };
        let (key, selector) = element;
        // Single and Array entries share one lifetime
        let unit = match kept.entry_type {
            EntryType::Dictionary => selector.clone(),
            EntryType::Single | EntryType::Array => None,
        };
        let mut result = self
            .store_owned(
                key,
                kept.entry_type,
                unit,
                StoreMode::Refresh,
                kept.lifetime,
            )
            .await;
        if result == Err(Error::NotFound) {
            tracing::info!(%key, "Storing the entry kept alive again");
            result = self
                .store_owned(
                    key,
                    kept.entry_type,
                    selector.clone(),
                    StoreMode::Write(kept.value.clone()),
                    kept.lifetime,
                )
                .await;
        }

        let mut owned = self.owned.borrow_mut();
        let element = (key, selector);
        let Some(current) = owned.keep_alive.get_mut(&element) else {
            return;
        };
        match result {
            Ok(response) => {
                current.due = self.next_refresh(response.lifetime.into());
                current.refreshing = false;
            }
            Err(e @ (Error::Conflict | Error::PermissionDenied)) => {
                // TODO: report to the application (APP-3)
                tracing::warn!(%key, error = %e, "The root rejected the refresh, stopping keep-alive");
                owned.keep_alive.remove(&element);
            }
            Err(e) => {
                tracing::debug!(%key, error = %e, "Refresh failed, retrying");
                current.due = Instant::now() + jitter(self.config.rpc_timeout * 6);
                current.refreshing = false;
            }
        }
    }

    /// APP-OP-2: the values of the first holder on the path or the root.
    async fn get(self: &Rc<Self>, get: Get) -> Result<Entry, Error> {
        let Get {
            key,
            entry_type,
            selector,
        } = get;
        match self
            .fetch(key, entry_type, selector, FetchMode::Values)
            .await?
        {
            Body::Values(values) => Ok(Entry {
                entry_type: values.entry_type.into(),
                elements: values
                    .elements
                    .0
                    .into_iter()
                    .map(|element| Element {
                        selector: element.selector.into(),
                        value: element.value.0,
                        lifetime: element.lifetime.into(),
                    })
                    .collect(),
            }),
            other => Err(unexpected(other)),
        }
    }

    /// APP-OP-3: the metadata of the first holder on the path or the root.
    async fn stat(self: &Rc<Self>, stat: Stat) -> Result<Metadata, Error> {
        let Stat {
            key,
            entry_type,
            selector,
        } = stat;
        let owner = self.secret.token(&key).fingerprint();
        match self
            .fetch(key, entry_type, selector, FetchMode::Stat(owner))
            .await?
        {
            Body::Stat(stat) => Ok(Metadata {
                entry_type: stat.entry_type.into(),
                exists: stat.exists,
                owned: stat.owned,
                lifetime: stat.lifetime.into(),
                element: stat
                    .element
                    .0
                    .map(|element| crate::store::UnitStat::from(element).into()),
            }),
            other => Err(unexpected(other)),
        }
    }

    /// APP-7: the locally stored entries.
    fn dump_local(&self) -> Vec<LocalEntry> {
        let now = Instant::now();
        let store = self.store.borrow();
        let overlay = self.overlay.borrow();
        store
            .entries(now)
            .map(|(key, entry)| LocalEntry {
                key: *key,
                entry_type: entry.entry_type(),
                role: match overlay.as_ref() {
                    // without kirad, this node is the root of every key (DHT-21)
                    None => Role::Root,
                    Some(overlay) if overlay.is_root(key) => Role::Root,
                    Some(overlay) if overlay.is_replica(key, self.config.redundancy) => {
                        Role::Replica
                    }
                    Some(_) => Role::Dislodged,
                },
                elements: store.local_elements(key, now),
            })
            .collect()
    }

    /// Sends a Fetch or Stat towards `key`.
    async fn fetch(
        self: &Rc<Self>,
        key: KeyId,
        entry_type: Option<EntryType>,
        selector: Option<Selector>,
        mode: FetchMode,
    ) -> Result<Body, Error> {
        let request = Body::Fetch(FetchReq {
            origin: self.own_origin(),
            hops: 0,
            key,
            entry_type: WireOption(entry_type.map(Into::into)),
            selector: selector.into(),
            mode,
        });
        match self.routed(request).await? {
            Body::Error(e) => Err(e.into()),
            body => Ok(body),
        }
    }

    /// Sends a Store, Delete or Refresh of this node's entry to the root (RPC-5).
    ///
    /// Writes and deletes use the next revision (DHT-19): if this node doesn't know the
    /// last one, e.g. after a restart, it learns it with a Stat first. A root holding a
    /// newer revision with this node's token (`Outdated`) means this node forgot it, so
    /// the request is repeated once with a revision above the root's.
    pub(super) async fn store_owned(
        self: &Rc<Self>,
        key: KeyId,
        entry_type: EntryType,
        selector: Option<Selector>,
        mode: StoreMode,
        lifetime: Duration,
    ) -> Result<StoreRsp, Error> {
        let token = self.secret.token(&key);
        let refresh = mode == StoreMode::Refresh;
        // the borrow must end before awaiting
        let known = self.owned.borrow().revisions.get(&key).copied();
        let mut revision = match known {
            Some(revision) => revision,
            None => self.learn_revision(key).await?,
        };
        if !refresh {
            // revisions never wrap (DHT-10)
            revision = revision.checked_add(1).ok_or(Error::Conflict)?;
        }

        for attempt in 0..2 {
            let request = Body::Store(StoreReq {
                origin: self.own_origin(),
                hops: 0,
                key,
                entry_type: entry_type.into(),
                selector: selector.clone().into(),
                revision,
                lifetime: lifetime.into(),
                token,
                mode: mode.clone().into(),
            });
            match self.routed(request).await? {
                Body::Stored(response) => {
                    self.owned.borrow_mut().revisions.insert(key, revision);
                    return Ok(response);
                }
                Body::Error(RpcError::Outdated { revision: stored })
                    if attempt == 0 && !refresh =>
                {
                    tracing::debug!(%key, revision, stored, "Resyncing the revision");
                    revision = stored.checked_add(1).ok_or(Error::Conflict)?;
                }
                Body::Error(e) => return Err(e.into()),
                other => return Err(unexpected(other)),
            }
        }
        Err(Error::Conflict)
    }

    /// The last revision of this node's entry `key`, learned with a Stat (DHT-19); 0 if
    /// there's no entry.
    async fn learn_revision(self: &Rc<Self>, key: KeyId) -> Result<u64, Error> {
        let owner = self.secret.token(&key).fingerprint();
        let revision = match self.fetch(key, None, None, FetchMode::Stat(owner)).await {
            Ok(Body::Stat(stat)) => stat.revision,
            Ok(other) => return Err(unexpected(other)),
            Err(Error::NotFound) => 0,
            Err(e) => return Err(e),
        };
        let mut owned = self.owned.borrow_mut();
        let known = owned.revisions.entry(key).or_insert(revision);
        *known = (*known).max(revision);
        Ok(*known)
    }

    /// This node as origin of its requests.
    ///
    /// Without kirad, the origin is unknown. Then this node answers its requests itself
    /// (see [Inner::routed]), so the origin never leaves the node.
    fn own_origin(&self) -> Origin {
        self.origin().unwrap_or(Origin {
            id: NodeId::UNDEFINED,
            address: Ipv6Addr::UNSPECIFIED,
        })
    }

    /// Answers a request of this node here or sends it towards its key and waits for the
    /// response.
    ///
    /// Without kirad or valid contacts, this node is the root of every key: it stores and
    /// answers its operations itself. Once contacts appear, the proactive restore (DHT-13)
    /// moves the entries to their roots (DHT-21).
    async fn routed(self: &Rc<Self>, request: Body) -> Result<Body, Error> {
        // `route` would drop the request without kirad
        let routed = if self.overlay.borrow().is_none() {
            Routed::Answer(self.answer_at_root(request))
        } else {
            self.route(request)
        };
        match routed {
            Routed::Answer(response) => Ok(response),
            Routed::Forward(next_hop, request) => self
                .transport
                .request(next_hop, request)
                .await
                .map_err(|e| match e {
                    RpcFailure::Timeout => Error::Timeout,
                    RpcFailure::TooLarge => Error::TooLarge,
                }),
            Routed::Drop => unreachable!("connected to kirad"),
        }
    }
}

fn unexpected(body: Body) -> Error {
    tracing::warn!(?body, "Unexpected response");
    Error::Timeout
}

impl From<RpcError> for Error {
    fn from(e: RpcError) -> Self {
        match e {
            RpcError::Unsupported => Self::Unsupported,
            RpcError::Token => Self::PermissionDenied,
            RpcError::Outdated { .. } => Self::Conflict,
            RpcError::NotFound => Self::NotFound,
            RpcError::TooLarge => Self::TooLarge,
            RpcError::Invalid => Self::invalid_argument("selector"),
            RpcError::HopLimit => Self::Timeout,
        }
    }
}
