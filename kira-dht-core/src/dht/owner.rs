//! The application operations and the behaviour of the data owner.
//!
//! Operations on the same key take effect one after another in call order
//! ([Operations]). The running one is an explicit state machine ([Op]): it says which
//! request to send next ([Flow::Send]), and is resumed with the response
//! ([Dht::resume_operation]). Requests this node answers itself, e.g. as root or without
//! kirad, resume it right away; others wait for the response of a pending RPC.

use std::{
    collections::{
        BTreeMap,
        VecDeque,
    },
    net::Ipv6Addr,
    time::{
        Duration,
        Instant,
    },
};

use kira_r2kad::domain::NodeId;

use super::{
    Dht,
    KeyRouted,
    Purpose,
    Routed,
};
use crate::{
    api::{
        Answer,
        Delete,
        Error,
        Get,
        LocalEntry,
        Metadata,
        Put,
        Request,
        RequestId,
        Role,
        Stat,
    },
    entry::{
        Element,
        Entry,
        EntryType,
        Selector,
    },
    key::KeyId,
    rpc::{
        FetchMode,
        FetchReq,
        Origin,
        PublishReq,
        PublishRsp,
        Response,
        RpcError,
        WireOption,
    },
    store::StoreMode,
    transport::RpcFailure,
    util::jitter,
};

/// What this node knows about the entries it owns.
#[derive(Debug, Default)]
pub(super) struct Owned {
    /// Last revision used per key
    ///
    /// A revision is unknown after a restart.
    revisions: BTreeMap<KeyId, u64>,
    /// Elements to keep alive (DHT-20).
    keep_alive: BTreeMap<(KeyId, Option<Selector>), KeepAlive>,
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
enum Operation {
    /// An application operation.
    Application(RequestId, Request),
    /// Refresh of an element kept alive.
    Refresh(Option<Selector>),
}

/// The operations per key: the running one and those waiting behind it.
///
/// A key is present while one of its operations runs.
#[derive(Debug, Default)]
pub(super) struct Operations(BTreeMap<KeyId, Queue>);

#[derive(Debug, Default)]
struct Queue {
    /// The operation waiting for the response of its pending RPC.
    running: Option<Op>,
    waiting: VecDeque<Operation>,
}

/// A running operation.
#[derive(Debug)]
enum Op {
    /// Waits for the values.
    Get(RequestId),
    /// Waits for the metadata.
    Stat(RequestId),
    /// Stores the value.
    Put {
        id: RequestId,
        put: Put,
        /// Requested lifetime.
        lifetime: Duration,
        store: StoreOwned,
    },
    /// Stores the tombstone.
    Delete {
        id: RequestId,
        selector: Option<Selector>,
        store: StoreOwned,
    },
    /// Refreshes an element kept alive, or stores it again.
    Refresh {
        selector: Option<Selector>,
        kept: KeepAlive,
        /// Whether the element is being stored again as the root lost it.
        rewriting: bool,
        store: StoreOwned,
    },
}

/// How an operation continues.
#[derive(Debug)]
enum Flow {
    /// Send this request towards the key and resume with its response.
    Send(KeyRouted),
    /// The operation is done.
    Done,
}

/// A Store, Delete or Refresh of this node's entry at the root (RPC-5).
///
/// Writes and deletes use the next revision (DHT-19): if this node doesn't know the
/// last one, e.g. after a restart, it learns it with a Stat first. A root holding a
/// newer revision with this node's token (`Outdated`) means this node forgot it, so
/// the request is repeated once with a revision above the root's.
#[derive(Debug)]
struct StoreOwned {
    entry_type: EntryType,
    selector: Option<Selector>,
    mode: StoreMode,
    lifetime: Duration,
    phase: StorePhase,
}

#[derive(Debug, Clone, Copy)]
enum StorePhase {
    /// Waits for the Stat telling the last revision.
    LearningRevision,
    /// Waits for the response to the Store with `revision`.
    Storing {
        revision: u64,
        /// The revision was taken from an `Outdated` response.
        resynced: bool,
    },
}

/// How a [StoreOwned] continues.
#[derive(Debug)]
enum StoreStep {
    /// Send this request towards the key.
    Send(KeyRouted),
    /// The root's answer.
    Done(Result<PublishRsp, Error>),
}

impl Dht {
    /// Starts an application operation.
    ///
    /// Operations on the same key take effect in call order.
    pub(super) fn application(&mut self, id: RequestId, request: Request) {
        match request.key() {
            Some(key) => self.enqueue(key, Operation::Application(id, request)),
            None => {
                let entries = self.dump_local();
                self.respond(id, Ok(Answer::DumpLocal(entries)));
            }
        }
    }

    /// Queues an operation on `key` behind the earlier ones.
    fn enqueue(&mut self, key: KeyId, operation: Operation) {
        match self.operations.0.get_mut(&key) {
            Some(queue) => queue.waiting.push_back(operation),
            None => {
                self.operations.0.insert(key, Queue::default());
                let started = self.begin(key, operation);
                self.run(key, started);
            }
        }
    }

    /// Continues the running operation on `key` with the response to its request.
    pub(super) fn resume_operation(&mut self, key: KeyId, result: Result<Response, Error>) {
        let Some(mut op) = self
            .operations
            .0
            .get_mut(&key)
            .and_then(|queue| queue.running.take())
        else {
            tracing::warn!(%key, "Response without a running operation");
            return;
        };
        let flow = self.resume(key, &mut op, result);
        self.run(key, Some((op, flow)));
    }

    /// Runs the operations on `key`, starting with `current`, until one waits for a
    /// response or none is left.
    fn run(&mut self, key: KeyId, mut current: Option<(Op, Flow)>) {
        loop {
            if let Some((op, flow)) = current.take()
                && self.drive(key, op, flow)
            {
                return;
            }
            let next = self
                .operations
                .0
                .get_mut(&key)
                .and_then(|queue| queue.waiting.pop_front());
            match next {
                Some(operation) => current = self.begin(key, operation),
                None => {
                    self.operations.0.remove(&key);
                    return;
                }
            }
        }
    }

    /// Sends the requests of `op` until it's done or waits for a response.
    ///
    /// Returns whether it waits.
    fn drive(&mut self, key: KeyId, mut op: Op, mut flow: Flow) -> bool {
        loop {
            let request = match flow {
                Flow::Done => return false,
                Flow::Send(request) => request,
            };
            let result = match self.routed(request) {
                Routed::Answer(response) => Ok(response),
                Routed::Forward(next_hop, request) => {
                    match self.transport.request(
                        next_hop,
                        request.into(),
                        1,
                        Purpose::Operation(key),
                        self.now,
                    ) {
                        Ok(()) => {
                            let queue = self.operations.0.get_mut(&key).expect("running");
                            assert!(queue.running.is_none(), "no pending request of key"); // requests per key are serialized
                            queue.running = Some(op);
                            return true;
                        }
                        Err(e) => Err(e.into()),
                    }
                }
            };
            flow = self.resume(key, &mut op, result);
        }
    }

    /// Answers a request of this node here or tells where to send it towards its key.
    ///
    /// Without kirad or valid contacts, this node is the root of every key: it stores and
    /// answers its operations itself. Once contacts appear, the proactive restore (DHT-13)
    /// moves the entries to their roots (DHT-21).
    fn routed(&mut self, request: KeyRouted) -> Routed {
        // `route` would drop the request without kirad
        if self.overlay.is_none() {
            Routed::Answer(self.answer_at_root(request))
        } else {
            self.route(request)
        }
    }

    /// Starts an operation on `key`.
    ///
    /// [`None`] if it's done already.
    fn begin(&mut self, key: KeyId, operation: Operation) -> Option<(Op, Flow)> {
        let (mut op, step) = match operation {
            Operation::Application(
                id,
                Request::Get(Get {
                    entry_type,
                    selector,
                    ..
                }),
            ) => {
                let request = self.fetch_request(key, entry_type, selector, FetchMode::Values);
                return Some((Op::Get(id), Flow::Send(request)));
            }
            Operation::Application(
                id,
                Request::Stat(Stat {
                    entry_type,
                    selector,
                    ..
                }),
            ) => {
                let owner = self.secret.token(&key).fingerprint();
                let request = self.fetch_request(key, entry_type, selector, FetchMode::Stat(owner));
                return Some((Op::Stat(id), Flow::Send(request)));
            }
            // APP-OP-1: stores the value at the root; answers the granted lifetime.
            Operation::Application(id, Request::Put(put)) => {
                if put.value.len() > self.config.max_value_size {
                    self.respond(id, Err(Error::TooLarge));
                    return None;
                }
                let lifetime = put.lifetime.unwrap_or(self.config.default_lifetime);
                let (store, step) = self.store_owned(
                    key,
                    put.entry_type,
                    put.selector.clone(),
                    StoreMode::Write(put.value.clone()),
                    lifetime,
                );
                let op = Op::Put {
                    id,
                    put,
                    lifetime,
                    store,
                };
                (op, step)
            }
            // APP-OP-4: replaces the element or entry with a tombstone at the root;
            // answers the remaining lifetime of the tombstone.
            Operation::Application(
                id,
                Request::Delete(Delete {
                    entry_type,
                    selector,
                    ..
                }),
            ) => {
                let (store, step) = self.store_owned(
                    key,
                    entry_type,
                    selector.clone(),
                    StoreMode::Delete,
                    Duration::ZERO,
                );
                (
                    Op::Delete {
                        id,
                        selector,
                        store,
                    },
                    step,
                )
            }
            Operation::Application(_, Request::DumpLocal) => unreachable!("not queued"),
            // DHT-20: if the root lost the element, it's stored again.
            Operation::Refresh(selector) => {
                let Some(kept) = self.owned.keep_alive.get(&(key, selector.clone())).cloned()
                else {
                    // deleted or overwritten meanwhile
                    return None;
                };
                // Single and Array entries share one lifetime
                let unit = match kept.entry_type {
                    EntryType::Dictionary => selector.clone(),
                    EntryType::Single | EntryType::Array => None,
                };
                let (store, step) = self.store_owned(
                    key,
                    kept.entry_type,
                    unit,
                    StoreMode::Refresh,
                    kept.lifetime,
                );
                let op = Op::Refresh {
                    selector,
                    kept,
                    rewriting: false,
                    store,
                };
                (op, step)
            }
        };
        let flow = self.store_step(key, &mut op, step);
        Some((op, flow))
    }

    /// Continues `op` with the response to its request.
    fn resume(&mut self, key: KeyId, op: &mut Op, result: Result<Response, Error>) -> Flow {
        let step = match op {
            // APP-OP-2: the values of the first holder on the path or the root.
            Op::Get(id) => {
                let response = result.and_then(|body| match body {
                    Response::Values(values) => Ok(Answer::Get(Entry {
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
                    })),
                    Response::Error(e) => Err(e.into()),
                    other => Err(unexpected(other)),
                });
                self.respond(*id, response);
                return Flow::Done;
            }
            // APP-OP-3: the metadata of the first holder on the path or the root.
            Op::Stat(id) => {
                let response = result.and_then(|body| match body {
                    Response::Stat(stat) => Ok(Answer::Stat(Metadata {
                        entry_type: stat.entry_type.into(),
                        exists: stat.exists,
                        owned: stat.owned,
                        lifetime: stat.lifetime.into(),
                        element: stat
                            .element
                            .0
                            .map(|element| crate::store::UnitStat::from(element).into()),
                    })),
                    Response::Error(e) => Err(e.into()),
                    other => Err(unexpected(other)),
                });
                self.respond(*id, response);
                return Flow::Done;
            }
            Op::Put { store, .. } | Op::Delete { store, .. } | Op::Refresh { store, .. } => {
                self.store_resume(key, store, result)
            }
        };
        self.store_step(key, op, step)
    }

    /// Continues a storing `op` after a step of its [StoreOwned].
    fn store_step(&mut self, key: KeyId, op: &mut Op, mut step: StoreStep) -> Flow {
        loop {
            let result = match step {
                StoreStep::Send(request) => return Flow::Send(request),
                StoreStep::Done(result) => result,
            };
            if let Op::Refresh {
                selector,
                kept,
                rewriting,
                store,
            } = op
                && result == Err(Error::NotFound)
                && !*rewriting
            {
                tracing::info!(%key, "Storing the entry kept alive again");
                *rewriting = true;
                let (rewrite, next) = self.store_owned(
                    key,
                    kept.entry_type,
                    selector.clone(),
                    StoreMode::Write(kept.value.clone()),
                    kept.lifetime,
                );
                *store = rewrite;
                step = next;
                continue;
            }
            self.stored(key, op, result);
            return Flow::Done;
        }
    }

    /// Finishes a storing `op` with the root's answer.
    fn stored(&mut self, key: KeyId, op: &Op, result: Result<PublishRsp, Error>) {
        match op {
            Op::Put {
                id, put, lifetime, ..
            } => {
                let response = result.map(|stored| {
                    let granted = stored.lifetime.into();
                    let element = (key, put.selector.clone());
                    if put.keep_alive {
                        let kept = KeepAlive {
                            entry_type: put.entry_type,
                            value: put.value.clone(),
                            lifetime: *lifetime,
                            due: self.next_refresh(granted),
                            refreshing: false,
                        };
                        self.owned.keep_alive.insert(element, kept);
                    } else {
                        self.owned.keep_alive.remove(&element);
                    }
                    Answer::Put(granted)
                });
                self.respond(*id, response);
            }
            Op::Delete { id, selector, .. } => {
                let response = result.map(|stored| {
                    // stop keeping the deleted elements alive
                    self.owned.keep_alive.retain(|(kept, kept_selector), _| {
                        *kept != key || (selector.is_some() && kept_selector != selector)
                    });
                    Answer::Delete(stored.lifetime.into())
                });
                self.respond(*id, response);
            }
            // If the root answers `Conflict` or `PermissionDenied`, refreshing stops
            // (APP-3); other failures are retried soon.
            Op::Refresh { selector, .. } => {
                let element = (key, selector.clone());
                if !self.owned.keep_alive.contains_key(&element) {
                    return;
                }
                let due = match result {
                    Ok(response) => self.next_refresh(response.lifetime.into()),
                    Err(e @ (Error::Conflict | Error::PermissionDenied)) => {
                        // TODO: report to the application (APP-3)
                        tracing::warn!(%key, error = %e, "The root rejected the refresh, stopping keep-alive");
                        self.owned.keep_alive.remove(&element);
                        return;
                    }
                    Err(e) => {
                        tracing::debug!(%key, error = %e, "Refresh failed, retrying");
                        self.now + jitter(&mut self.rng, self.config.rpc_timeout * 6)
                    }
                };
                let current = self.owned.keep_alive.get_mut(&element).expect("checked");
                current.due = due;
                current.refreshing = false;
            }
            Op::Get(_) | Op::Stat(_) => unreachable!("not storing"),
        }
    }

    /// Starts storing `mode` at the root of `key`.
    fn store_owned(
        &self,
        key: KeyId,
        entry_type: EntryType,
        selector: Option<Selector>,
        mode: StoreMode,
        lifetime: Duration,
    ) -> (StoreOwned, StoreStep) {
        let mut store = StoreOwned {
            entry_type,
            selector,
            mode,
            lifetime,
            phase: StorePhase::LearningRevision,
        };
        let step = match self.owned.revisions.get(&key) {
            Some(&known) => self.store_revision(key, &mut store, known),
            None => {
                let owner = self.secret.token(&key).fingerprint();
                StoreStep::Send(self.fetch_request(key, None, None, FetchMode::Stat(owner)))
            }
        };
        (store, step)
    }

    /// Sends the Store following the last revision `known`.
    fn store_revision(&self, key: KeyId, store: &mut StoreOwned, known: u64) -> StoreStep {
        let revision = if store.mode == StoreMode::Refresh {
            known
        } else {
            // revisions never wrap (DHT-10)
            match known.checked_add(1) {
                Some(revision) => revision,
                None => return StoreStep::Done(Err(Error::Conflict)),
            }
        };
        store.phase = StorePhase::Storing {
            revision,
            resynced: false,
        };
        StoreStep::Send(self.store_request(key, store, revision))
    }

    /// Continues storing with the response to the last request.
    fn store_resume(
        &mut self,
        key: KeyId,
        store: &mut StoreOwned,
        result: Result<Response, Error>,
    ) -> StoreStep {
        match store.phase {
            // the last revision of this node's entry `key`; 0 if there's no entry
            StorePhase::LearningRevision => {
                let revision = match result {
                    Ok(Response::Stat(stat)) => stat.revision,
                    Ok(Response::Error(RpcError::NotFound)) => 0,
                    Ok(Response::Error(e)) => return StoreStep::Done(Err(e.into())),
                    Ok(other) => return StoreStep::Done(Err(unexpected(other))),
                    Err(e) => return StoreStep::Done(Err(e)),
                };
                let known = self.owned.revisions.entry(key).or_insert(revision);
                *known = (*known).max(revision);
                let known = *known;
                self.store_revision(key, store, known)
            }
            StorePhase::Storing { revision, resynced } => match result {
                Ok(Response::Published(response)) => {
                    self.owned.revisions.insert(key, revision);
                    StoreStep::Done(Ok(response))
                }
                Ok(Response::Error(RpcError::Outdated { revision: stored }))
                    if !resynced && store.mode != StoreMode::Refresh =>
                {
                    tracing::debug!(%key, revision, stored, "Resyncing the revision");
                    let Some(revision) = stored.checked_add(1) else {
                        return StoreStep::Done(Err(Error::Conflict));
                    };
                    store.phase = StorePhase::Storing {
                        revision,
                        resynced: true,
                    };
                    StoreStep::Send(self.store_request(key, store, revision))
                }
                Ok(Response::Error(e)) => StoreStep::Done(Err(e.into())),
                Ok(other) => StoreStep::Done(Err(unexpected(other))),
                Err(e) => StoreStep::Done(Err(e)),
            },
        }
    }

    /// A Store of this node's entry `key` with `revision`.
    fn store_request(&self, key: KeyId, store: &StoreOwned, revision: u64) -> KeyRouted {
        KeyRouted::Publish(PublishReq {
            origin: self.own_origin(),
            hops: 0,
            key,
            entry_type: store.entry_type.into(),
            selector: store.selector.clone().into(),
            revision,
            lifetime: store.lifetime.into(),
            token: self.secret.token(&key),
            mode: store.mode.clone().into(),
        })
    }

    /// A Fetch or Stat of `key`.
    fn fetch_request(
        &self,
        key: KeyId,
        entry_type: Option<EntryType>,
        selector: Option<Selector>,
        mode: FetchMode,
    ) -> KeyRouted {
        KeyRouted::Fetch(FetchReq {
            origin: self.own_origin(),
            hops: 0,
            key,
            entry_type: WireOption(entry_type.map(Into::into)),
            selector: selector.into(),
            mode,
        })
    }

    /// Time of the next refresh of an element with the granted lifetime: every keep-alive
    /// interval with jitter, but never later than half the granted lifetime (DHT-20).
    fn next_refresh(&mut self, granted: Duration) -> Instant {
        self.now + jitter(&mut self.rng, self.config.keepalive_interval).min(granted / 2)
    }

    /// Time of the next refresh of an element kept alive.
    pub(super) fn next_keep_alive(&self) -> Option<Instant> {
        self.owned
            .keep_alive
            .values()
            .filter(|kept| !kept.refreshing)
            .map(|kept| kept.due)
            .min()
    }

    /// Queues the refreshes that are due.
    pub(super) fn keep_alive(&mut self) {
        let now = self.now;
        let due: Vec<(KeyId, Option<Selector>)> = self
            .owned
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

    /// APP-7: the locally stored entries.
    fn dump_local(&self) -> Vec<LocalEntry> {
        let now = self.now;
        self.store
            .entries(now)
            .map(|(key, entry)| LocalEntry {
                key: *key,
                entry_type: entry.entry_type(),
                role: match &self.overlay {
                    // without kirad, this node is the root of every key (DHT-21)
                    None => Role::Root,
                    Some(overlay) if overlay.is_root(key) => Role::Root,
                    Some(_) if self.draining.contains_key(key) => Role::Draining,
                    Some(overlay) if overlay.is_replica(key, self.config.redundancy) => {
                        Role::Replica
                    }
                    Some(_) if self.dislodged.contains(key) => Role::Dislodged,
                    // entries of no replica that aren't dislodged drain: reconciled after
                    // every input (DHT-24)
                    Some(_) => Role::Draining,
                },
                elements: self.store.local_elements(key, now),
            })
            .collect()
    }

    /// This node as origin of its requests.
    ///
    /// Without kirad, the origin is unknown. Then this node answers its requests itself
    /// (see [Dht::routed]), so the origin never leaves the node.
    fn own_origin(&self) -> Origin {
        self.origin().unwrap_or(Origin {
            id: NodeId::UNDEFINED,
            address: Ipv6Addr::UNSPECIFIED,
        })
    }
}

fn unexpected(response: Response) -> Error {
    tracing::warn!(?response, "Unexpected response");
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

impl From<RpcFailure> for Error {
    fn from(e: RpcFailure) -> Self {
        match e {
            RpcFailure::Timeout => Self::Timeout,
            RpcFailure::TooLarge => Self::TooLarge,
        }
    }
}
