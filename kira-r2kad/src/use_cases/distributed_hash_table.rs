use core::time::Duration;
use std::{
    collections::HashMap,
    fmt::Debug,
    marker::PhantomData,
    ops::Deref,
};

use derive_more::Display;
use tracing::{
    Level,
    instrument,
};

use crate::{
    domain::{
        Age,
        Contact,
        NodeId,
        Nonce,
        ProtocolMessage,
        ProtocolMessageKind,
        RoutingTable,
        ULNState,
        ULNTable,
        UnderlayNeighborId,
        dht,
        dht::{
            EntryMeta,
            LocalHashTable,
            RedundancyFactor,
        },
        protocol_message::{
            ReqRspMessage,
            dht::{
                FetchErr,
                FetchReqData,
                FetchRspData,
                LHTInput,
                LHTOutput,
                StoreErr,
                StoreOk,
                StoreReqData,
                StoreResult,
                StoreRspData,
            },
            wire::WireFormatMessage,
        },
    },
    use_cases::{
        ApiEvent,
        ContactEvent,
        EventHandler,
        NeverError,
        TimerId,
        UseCase,
        UseCaseContext,
        UseCaseEvent,
        UseCaseRuntime,
        UseCaseState,
    },
};

/// Default interval between garbage collections of the [LocalHashTable].
///
/// To prevent synchronization with other nodes, the actual interval is
/// chosen randomly between 0.5x and 1.5x of this base value.
pub const DEFAULT_COLLECT_INTERVAL: Duration = Duration::from_mins(1);

/// A key-value pair is evicted from the [LocalHashTable] if not accessed for the duration.
pub const DEFAULT_KEY_VALUE_TIMEOUT: Duration = Duration::from_hours(4);

/// A node doesn't republish a key for the duration after it republished the key
/// or received a store of the key (see [`republish_suppression_window`]).
///
/// [`republish_suppression_window`]: DistributedHashTableConfig::republish_suppression_window
pub const DEFAULT_REPUBLISH_SUPPRESSION_WINDOW: Duration = Duration::from_mins(5);

/// Configuration for [DistributedHashTable].
#[derive(Debug, Eq, PartialEq, Clone)]
pub struct DistributedHashTableConfig {
    /// Interval between garbage collections of the [LocalHashTable].
    ///
    /// The garbage collection evicts expired entries from the [LocalHashTable].
    /// To prevent synchronization with other nodes, the actual interval is
    /// chosen randomly between 0.5x and 1.5x of this base value.
    ///
    /// A shorter [Duration] improves the memory footprint by cleaning up
    /// expired entries sooner, but increases CPU overhead.
    /// A longer duration reduces CPU usage but allows expired entries
    /// to persist in memory longer.
    pub collect_interval: Duration,

    /// A key-value pair is considered _expired_ if wasn't accessed for the
    /// entire duration.
    ///
    /// Expired key-value paires get periodically _evicted_ ([`collect_interval`]).
    ///
    /// A key-value pair is accessed by a successful store or fetch request.
    ///
    /// [`collect_interval`]: DistributedHashTableConfig::collect_interval
    pub key_value_timeout: Duration,

    /// The number of nodes storing a key-value pair: the node closest to the key and the
    /// closest contacts of it, to which it replicates the pair.
    pub redundancy_factor: RedundancyFactor,

    /// A node republishes a key at most once in this window: republishing the key
    /// or receiving a store of it (from the publisher or another replica)
    /// suppresses the periodic republish of the key ([`collect_interval`]) until
    /// the window has passed.
    ///
    /// With k replicas, the first replica whose garbage collection finds the
    /// window passed republishes the key to the others, so the key is republished
    /// about once per window instead of once per replica and collect interval.
    ///
    /// [`collect_interval`]: DistributedHashTableConfig::collect_interval
    pub republish_suppression_window: Duration,
}

impl Default for DistributedHashTableConfig {
    /// Creates a new instance of [DistributedHashTableConfig] with default settings.
    ///
    /// # Example
    ///
    /// ```
    /// use kira_r2kad::use_cases::distributed_hash_table::{
    ///     DistributedHashTableConfig,
    ///     DEFAULT_COLLECT_INTERVAL,
    ///     DEFAULT_REPUBLISH_SUPPRESSION_WINDOW,
    ///     DEFAULT_KEY_VALUE_TIMEOUT
    /// };
    /// use kira_r2kad::domain::dht::RedundancyFactor;
    ///
    /// let config = DistributedHashTableConfig::default();
    ///
    /// assert_eq!(config.collect_interval, DEFAULT_COLLECT_INTERVAL);
    /// assert_eq!(config.key_value_timeout, DEFAULT_KEY_VALUE_TIMEOUT);
    /// assert_eq!(config.republish_suppression_window, DEFAULT_REPUBLISH_SUPPRESSION_WINDOW);
    /// assert_eq!(config.redundancy_factor, RedundancyFactor::default());
    /// ```
    fn default() -> Self {
        Self {
            collect_interval: DEFAULT_COLLECT_INTERVAL,
            key_value_timeout: DEFAULT_KEY_VALUE_TIMEOUT,
            republish_suppression_window: DEFAULT_REPUBLISH_SUPPRESSION_WINDOW,
            redundancy_factor: RedundancyFactor::default(),
        }
    }
}

#[derive(Debug, Display, Eq, PartialEq, Clone)]
pub enum TimerHook {
    #[display("GarbageCollection")]
    GarbageCollection,
}

/// Represents the state of the [DistributedHashTable] UseCase.
///
/// # Enum Variants
///
/// - `Initialized`: Initial state of the DHT protocol.
/// - `Running(TimerId)`: State when the DHT protocol is running.
///   - `TimerId`: id of the garbage-collection-timer to listen for.
/// - `Error`: Error state in the DHT protocol.
#[derive(Debug, Eq, PartialEq, Clone, Default)]
pub enum DHTState {
    #[default]
    Initialized,
    Running {
        timer_hooks: HashMap<TimerId, TimerHook>,
    },
    Error,
}

/// The [DistributedHashTable] UseCase.
///
/// The use case provides the following functionality of the DHT:
///
/// 1. **Key-based Routing (KBR)**:
///    Routes [StoreReq] and [FetchReq] to the key-wise closest node.
///    Each overlay hop sends the request to the NodeIP of the contact in its routing table
///    that is closest to the key, via the forwarding tier, so the nodes on the paths between
///    the overlay hops don't process it. Responses go to the NodeIP of the requester.
/// 2. **Recursive DHT-Value Lookups**:
///    Checks _at each overlay hop_ if the node has stored the key-value pair.
/// 3. **Redundancy**:
///    The closest node replicates a stored key-value pair to its closest contacts to the
///    key ([`redundancy_factor`] nodes in total).
/// 4. **Storage Backend**:
///    Utilizes a [LocalHashTable] to manage and store key-value data.
///    In particular the [UseCase] periodically evicts expired key-value pairs from
///    its [LocalHashTable] (soft-state).
///    The interval is configurable: [`collect_interval`].
/// 5. **Key Re-Publishing**:
///    Ensures availability under node churn.
///    - _Actively republishes_ key-value pairs to newly joined nodes
///      if the node is key-wise closer to the key-value pair and this node was the
///      closest node to the key before. Nodes holding a pair only as a replica don't
///      hand it over, so it isn't spread to every closer node learned during convergence.
///    - _Periodically republishes_ key-value pairs to its closest contacts to the key
///      to account for node churn, if this node is one of the [`redundancy_factor`]
///      closest nodes to the key. Other nodes let the pair expire.
///
/// For injecting new requests into the network see the [DistributedHashTableInjector] use case.
///
/// # Generics
///
/// - `C`: [UseCaseContext] in which the UseCase is running in.
/// - `H`: [LocalHashTable] type used.
/// - `BUCKET_SIZE`: Bucket size of the [RoutingTable].
///
/// [StoreReq]: ProtocolMessage::StoreReq
/// [FetchReq]: ProtocolMessage::FetchReq
/// [DistributedHashTableInjector]: super::distributed_hash_table_injector::DistributedHashTableInjector
/// [`collect_interval`]: DistributedHashTableConfig::collect_interval
/// [`redundancy_factor`]: DistributedHashTableConfig::redundancy_factor
#[derive(Debug)]
pub struct DistributedHashTable<C, H, const BUCKET_SIZE: usize> {
    _c: PhantomData<C>,
    state: DHTState,
    config: DistributedHashTableConfig,
    hash_table: H,
}

impl<C, H: Default, const BUCKET_SIZE: usize> DistributedHashTable<C, H, BUCKET_SIZE> {
    /// Creates a new instance of the [DistributedHashTable].
    ///
    /// # Arguments
    ///
    /// - `config` - The configuration object for the [DistributedHashTable].
    pub fn new(config: DistributedHashTableConfig) -> Self {
        Self {
            _c: PhantomData,
            state: DHTState::default(),
            config,
            hash_table: H::default(),
        }
    }
}

impl<C, H: Default, const BUCKET_SIZE: usize> Default for DistributedHashTable<C, H, BUCKET_SIZE> {
    /// Constructs a new [DistributedHashTable] instance with the default configuration.
    fn default() -> Self {
        Self::new(DistributedHashTableConfig::default())
    }
}

impl UseCaseState for DHTState {
    fn is_error(&self) -> bool {
        self == &Self::Error
    }
}

impl<C, H, const BUCKET_SIZE: usize> DistributedHashTable<C, H, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    H: LocalHashTable + Clone,
    H::StoreOk: Into<StoreOk>,
    H::StoreErr: Into<StoreErr>,
    H::FetchErr: Into<FetchErr>,
{
    // ========== Sending Message Helper ==========
    fn send_store_rsp(context: &C, store_res: StoreResult, msgid: Nonce, requester: NodeId) {
        let rsp = dht::construct_dht_msg(
            context,
            ProtocolMessageKind::StoreRsp,
            msgid,
            requester,
            StoreRspData { status: store_res },
        );
        tracing::trace!(target: "distributed_hash_table", protocol_message = ?rsp, "Sending StoreRsp");
        dht::send_to_node(context, rsp, requester);
    }

    fn send_fetch_rsp(
        context: &C,
        data: Result<LHTOutput, FetchErr>,
        msgid: Nonce,
        requester: NodeId,
    ) {
        let rsp = dht::construct_dht_msg(
            context,
            ProtocolMessageKind::FetchRsp,
            msgid,
            requester,
            FetchRspData { data },
        );
        tracing::trace!(target: "distributed_hash_table", protocol_message = ?rsp, "Sending FetchRsp");
        dht::send_to_node(context, rsp, requester);
    }

    /// Sends a store of the key-value pairs that doesn't get a response (fire and forget)
    /// to the `node`, e.g., a replica or a republish.
    fn send_replica(
        context: &C,
        key: NodeId,
        values: impl IntoIterator<Item = LHTInput>,
        last_accessed_ms: Age,
        node: NodeId,
    ) {
        // TODO: make this more efficient by just sending one big request
        for data in values {
            let req = dht::construct_dht_msg(
                context,
                ProtocolMessageKind::StoreReq,
                Nonce::random(), // fire and forget, no distinct Nonce needed
                node,
                StoreReqData {
                    handle: key,
                    data,
                    last_accessed_ms: Some(last_accessed_ms),
                },
            );
            dht::send_to_node(context, req, node);
        }
    }

    /// The contacts closest to the key that store the replicas of a key-value pair
    /// besides this node.
    fn replica_nodes(&self, context: &C, key: &NodeId) -> Vec<NodeId> {
        let replicas = self
            .config
            .redundancy_factor
            .resolve(BUCKET_SIZE)
            .get()
            .saturating_sub(1);
        if replicas == 0 {
            return Vec::new();
        }
        context
            .routing_table()
            .closest(key, replicas)
            .into_iter()
            .map(|(_, contact)| *contact.id())
            .collect()
    }

    // ========== Handle Requests ==========

    #[instrument(
        level = Level::DEBUG,
        target = "distributed_hash_table",
        skip_all,
        fields(
            key = %message.data.handle,
            destination = %message.dest_id(),
        )
    )]
    fn handle_store_req(&mut self, context: &C, message: ReqRspMessage<StoreReqData<LHTInput>>) {
        let destination = *message.dest_id();
        // the source route only consists of the previous and this overlay hop
        let requester = *message.common_header.src_node_id();
        let msg_id = message.msg_id();

        // route to the node closest to the destination (the key or, for replicas, a node)
        if destination != *context.root_id() {
            let next_hop = dht::next_overlay_hop(context, &destination);
            if next_hop != *context.root_id() {
                tracing::trace!(
                    target: "distributed_hash_table",
                    %next_hop,
                    "Route StoreReq to next overlay hop by key-based routing",
                );
                return dht::send_to_node(context, message, next_hop);
            }
        }

        let StoreReqData {
            handle: key,
            data: value,
            last_accessed_ms,
        } = message.data;
        let now = context.runtime().current_time();

        match (self.hash_table.store(key, value.clone()), last_accessed_ms) {
            // a replica or republish of another node: fire and forget, no StoreRsp
            (Ok(_), Some(last_accessed)) => {
                tracing::debug!(
                    target: "distributed_hash_table",
                    reason = "final destination",
                    "Register republish StoreReq",
                );

                let last_accessed = now
                    .checked_sub(last_accessed.into())
                    .expect("relative last_accessed underflow");

                let meta = self
                    .hash_table
                    .meta_mut(&key)
                    .expect("metadata present for successfully stored key-value pair");
                meta.access(last_accessed);
                // The sender republished the key to all k closest nodes:
                // this node doesn't need to republish it in the suppression window.
                meta.republished(now);
            }
            (Err(err), Some(_)) => {
                let err: StoreErr = err.into();
                tracing::debug!(
                    target: "distributed_hash_table",
                    ?err,
                    "Failed to store replica",
                );
            }
            // a store of the publisher: this node is the closest node to the key
            (Ok(ok), None) => {
                let meta = self
                    .hash_table
                    .meta_mut(&key)
                    .expect("metadata present for successfully stored key-value pair");
                meta.access(now);
                // the replicas are stored now
                meta.republished(now);

                let replicas = self.replica_nodes(context, &key);
                tracing::debug!(
                    target: "distributed_hash_table",
                    reason = "closest node",
                    ?replicas,
                    "Responding to StoreReq with StoreRsp and replicating",
                );
                Self::send_store_rsp(context, Ok(ok.into()), msg_id, requester);
                for node in replicas {
                    Self::send_replica(context, key, [value.clone()], Age::from(0), node);
                }
            }
            (Err(err), None) => {
                let store_res = Err(err.into());
                tracing::debug!(
                    target: "distributed_hash_table",
                    ?store_res,
                    "Responding to StoreReq with StoreRsp",
                );
                Self::send_store_rsp(context, store_res, msg_id, requester);
            }
        }
    }

    #[instrument(
        level = Level::DEBUG,
        target = "distributed_hash_table",
        skip_all,
        fields(
            key = %message.data.handle,
            destination = %message.dest_id(),
        )
    )]
    fn handle_fetch_req(&mut self, context: &C, message: ReqRspMessage<FetchReqData>) {
        let key = &message.data.handle;
        // the source route only consists of the previous and this overlay hop
        let requester = *message.common_header.src_node_id();
        let fetch_err = match self.hash_table.fetch(key).map(|values| values.collect()) {
            Ok(values) => {
                // record access
                self.hash_table
                    .meta_mut(key)
                    .expect("metadata present for successfully stored key-value pair")
                    .access(context.runtime().current_time());

                tracing::debug!(
                    target: "distributed_hash_table",
                    reason = "value stored",
                    "Responding to FetchReq with FetchRsp",
                );
                return Self::send_fetch_rsp(context, Ok(values), message.msg_id(), requester);
            }
            Err(fetch_err) => fetch_err,
        };

        let destination = *message.dest_id();
        if destination != message.data.handle {
            // the message is going to routed by destination
            // therefor the resulting routing will not be key-based routing
            tracing::warn!(
                target: "distributed_hash_table",
                key = %message.data.handle,
                destination = %message.dest_id(),
                "Received FetchReq where destination doesn't match requested key",
            );
        }

        // route to next overlay hop (ideally this results in key-based routing)
        let next_hop = dht::next_overlay_hop(context, &destination);
        if destination == *context.root_id() || next_hop == *context.root_id() {
            tracing::debug!(
                target: "distributed_hash_table",
                reason = "final destination",
                "Responding to FetchReq with FetchRsp",
            );
            return Self::send_fetch_rsp(
                context,
                Err(fetch_err.into()),
                message.msg_id(),
                requester,
            );
        }

        tracing::trace!(
            target: "distributed_hash_table",
            reason = "value not stored",
            %next_hop,
            "Route FetchReq to next overlay hop",
        );
        dht::send_to_node(context, message, next_hop);
    }

    // ========== Republishing ==========
    fn key_republish_needed(&self, context: &C, key: &NodeId) -> bool {
        let Some(meta) = self.hash_table.meta(key) else {
            // keys not stored don't need republishing
            return false;
        };
        let last_republish = meta.last_republish();

        match last_republish {
            Some(last_republish) => {
                let not_republished = context
                    .runtime()
                    .current_time()
                    .saturating_duration_since(last_republish);
                if not_republished > self.config.republish_suppression_window {
                    tracing::debug!(
                        target: "distributed_hash_table",
                        %key,
                        reason = "republish not suppressed",
                        republish_suppress_window_ms = self.config.republish_suppression_window.as_millis(),
                        not_republished_ms = not_republished.as_millis(),
                        "Republish key",
                    );
                    true
                } else {
                    tracing::trace!(
                        target: "distributed_hash_table",
                        %key,
                        republish_suppress_window_ms = self.config.republish_suppression_window.as_millis(),
                        not_republished_ms = not_republished.as_millis(),
                        "Republish key suppressed",
                    );
                    false
                }
            }
            None => {
                tracing::debug!(
                    target: "distributed_hash_table",
                    %key,
                    reason = "never republished",
                    "Republish key",
                );
                true
            }
        }
    }

    /// The number of contacts closer (XOR distance) to the key than this node, counted
    /// among the `n` contacts closest to the key, except the contact with the `except` id.
    fn contacts_closer_than_root(
        context: &C,
        key: &NodeId,
        n: usize,
        except: Option<&NodeId>,
    ) -> usize {
        let root_distance = context.root_id() ^ key;
        context
            .routing_table()
            .closest(key, n + usize::from(except.is_some()))
            .iter()
            .filter(|(_, contact)| Some(contact.id()) != except)
            .filter(|(_, contact)| (contact.id() ^ key) < root_distance)
            .take(n)
            .count()
    }

    /// Whether this node is one of the [`redundancy_factor`] closest nodes to the key
    /// according to its routing table, i.e., stores one of the intended replicas.
    ///
    /// [`redundancy_factor`]: DistributedHashTableConfig::redundancy_factor
    fn is_replica_node(&self, context: &C, key: &NodeId) -> bool {
        let redundancy = self.config.redundancy_factor.resolve(BUCKET_SIZE).get();
        Self::contacts_closer_than_root(context, key, redundancy, None) < redundancy
    }

    fn republish_to_contact_if_closer(&mut self, context: &C, contact: Contact) {
        let now = context.runtime().current_time();

        for (key, values) in self.hash_table.fetch_all() {
            // only replicate at contacts closer (XOR distance) to the key than this node
            if (contact.id() ^ key) >= (context.root_id() ^ key) {
                continue;
            }
            // Only the node that was closest to the key hands it over: a node holding the
            // key as a replica would spread it to every closer node it learns, e.g., while
            // the routing converges, and all of these would republish it.
            if Self::contacts_closer_than_root(context, key, 1, Some(contact.id())) > 0 {
                continue;
            }
            log::debug!(target: "distributed_hash_table", "Replicate local hash entry at nearer node: [{}] at [{}]", key, contact.id());

            let last_accessed_ms = self.last_accessed_age(key, now);
            Self::send_replica(context, *key, values, last_accessed_ms, *contact.id());
        }
    }

    /// The age of the last access of the key, sent with replicas and republishes.
    fn last_accessed_age(&self, key: &NodeId, now: std::time::Instant) -> Age {
        self.hash_table
            .meta(key)
            .expect("key in LocalHashTable should have metadata attached")
            .last_access()
            .map_or(Age::from(0), |last_access| {
                Age::from(now.saturating_duration_since(last_access).as_millis() as u64)
            })
    }

    /// Republishes the key-value pairs of the key to the closest contacts to the key.
    #[instrument(
        level = Level::TRACE,
        target = "distributed_hash_table",
        skip(self, context),
    )]
    fn republish_key(&mut self, context: &C, key: &NodeId) {
        let Ok(values) = self.hash_table.fetch(key) else {
            return;
        };
        let values: Vec<_> = values.collect();
        let now = context.runtime().current_time();
        let last_accessed_ms = self.last_accessed_age(key, now);

        for node in self.replica_nodes(context, key) {
            Self::send_replica(
                context,
                *key,
                values.iter().cloned(),
                last_accessed_ms,
                node,
            );
        }

        // suppresses further republishes of the key in the suppression window
        self.hash_table
            .meta_mut(key)
            .expect("key in LocalHashTable should have metadata attached")
            .republished(now);
    }
}

impl<C, H, const BUCKET_SIZE: usize> DistributedHashTable<C, H, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    H: LocalHashTable + Clone,
    H::StoreOk: Into<StoreOk>,
    H::StoreErr: Into<StoreErr>,
    H::FetchErr: Into<FetchErr>,
{
    #[instrument(
        level = Level::TRACE,
        target = "distributed_hash_table",
        skip(self, context),
    )]
    fn garbage_collection(&mut self, context: &C) {
        let now = context.runtime().current_time();
        let keys = self
            .hash_table
            .fetch_all()
            .map(|(k, _)| *k)
            .collect::<Vec<_>>();

        for key in keys {
            let meta = self
                .hash_table
                .meta(&key)
                .expect("key in LocalHashTable should have metadata attached");

            // 1. Evict expired key
            let last_access = meta.last_access();
            let expired = match last_access {
                Some(last_access) => {
                    let not_accessed = now.saturating_duration_since(last_access);
                    if not_accessed > self.config.key_value_timeout {
                        tracing::debug!(
                            target: "distributed_hash_table",
                            %key,
                            reason = "expired",
                            not_accessed_ms = not_accessed.as_millis(),
                            "Remove key from local hash table",
                        );
                        true
                    } else {
                        tracing::trace!(
                            target: "distributed_hash_table",
                            %key,
                            reason = "not expired",
                            not_accessed_ms = not_accessed.as_millis(),
                            "Not considering key for eviction",
                        );
                        false
                    }
                }
                None => {
                    tracing::warn!( // warn since this shouldn't happen (store counts as access)
                        target: "distributed_hash_table",
                        %key,
                        reason = "never accessed",
                        "Remove key from local hash table",
                    );
                    true
                }
            };
            if expired {
                assert!(self.hash_table.remove(&key));
                continue;
            }

            // 2. Republish key, only at the intended replica nodes: other nodes got it as
            // a replica from a node that was closest before the routing converged, or
            // aren't among the closest nodes anymore, and let it expire.
            if !self.is_replica_node(context, &key) {
                tracing::trace!(
                    target: "distributed_hash_table",
                    %key,
                    "Not republishing key: not a replica node",
                );
                continue;
            }
            if self.key_republish_needed(context, &key) {
                self.republish_key(context, &key);
            }
        }
    }
}

impl<C, H, const BUCKET_SIZE: usize> EventHandler for DistributedHashTable<C, H, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    H: LocalHashTable + Clone,
    H::StoreOk: Into<StoreOk>,
    H::StoreErr: Into<StoreErr>,
    H::FetchErr: Into<FetchErr>,
{
    type Context = C;
    type Error = NeverError;
    type Value = ();

    #[instrument(
        // the state is formatted for every event: only when tracing
        level = Level::TRACE,
        target = "distributed_hash_table",
        "distributed_hash_table",
        skip(self, context, event),
        fields(
            state = ?self.state,
            config = ?self.config
        )
    )]
    fn handle_event(
        &mut self,
        context: &C,
        event: UseCaseEvent,
    ) -> Result<Self::Value, Self::Error> {
        match (event, &mut self.state) {
            // ========== Respond to Requests ==========
            // from the previous overlay hop or this node
            (
                UseCaseEvent::NodeIpMessage(ProtocolMessage::StoreReq(req), _)
                | UseCaseEvent::Message(ProtocolMessage::StoreReq(req), _),
                _,
            ) => {
                self.handle_store_req(context, req);
            }
            (
                UseCaseEvent::NodeIpMessage(ProtocolMessage::FetchReq(req), _)
                | UseCaseEvent::Message(ProtocolMessage::FetchReq(req), _),
                _,
            ) => {
                self.handle_fetch_req(context, req);
            }
            // ========== Handle Timers ==========
            (UseCaseEvent::Timer(ref id), DHTState::Running { timer_hooks }) => {
                match timer_hooks.remove(id) {
                    Some(TimerHook::GarbageCollection) => {
                        // register timer first to use &mut self later
                        let timer_id = context
                            .runtime()
                            .register_rand_timer(self.config.collect_interval);
                        timer_hooks.insert(timer_id, TimerHook::GarbageCollection);

                        self.garbage_collection(context);
                    }
                    None => {}
                };
            }
            // ========== Republish values ==========
            (UseCaseEvent::Contact(contact_event), _) => match *contact_event {
                ContactEvent::New(contact) => self.republish_to_contact_if_closer(context, contact),
                ContactEvent::Updated { new, old } if new.is_valid() && !old.is_valid() => {
                    self.republish_to_contact_if_closer(context, *new);
                }
                ContactEvent::Updated { new, old } if new.is_valid() && new.id() != old.id() => {
                    self.republish_to_contact_if_closer(context, *new);
                }
                _ => {}
            },
            // ========== API Calls ==========
            (UseCaseEvent::API(ApiEvent::LocalHashTable(callback)), _) => {
                let table_dump = self
                    .hash_table
                    .fetch_all()
                    .map(|(k, vs)| (*k, vs.collect()))
                    .collect();

                if let Err(e) = callback.send(table_dump) {
                    log::error!(target: "distributed_hash_table", "Failed to send local hash table: {e:?}");
                }
            }
            _ => {}
        }

        Ok(())
    }
}

impl<C, H, const BUCKET_SIZE: usize> UseCase for DistributedHashTable<C, H, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    H: LocalHashTable + Clone,
    H::StoreOk: Into<StoreOk>,
    H::StoreErr: Into<StoreErr>,
    H::FetchErr: Into<FetchErr>,
{
    type State = DHTState;

    fn start(&mut self, context: &C) -> Result<(), Self::Error> {
        let timer_id = context
            .runtime()
            .register_rand_timer(self.config.collect_interval);

        self.state = DHTState::Running {
            timer_hooks: std::iter::once((timer_id, TimerHook::GarbageCollection)).collect(),
        };

        Ok(())
    }

    fn state(&self) -> &Self::State {
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use std::{
        rc::Rc,
        time::{
            Duration,
            Instant,
        },
    };

    use super::*;
    use crate::{
        Output,
        context::{
            ContextConfig,
            SyncContext,
        },
        domain::{
            Contact,
            NodeId,
            Path,
            ProtocolMessage,
            SafeStateSeqNr,
            SourceRoute,
            StateSeqNr,
            UnderlayNeighborId,
            UnderlayNeighborSource,
            dht::SingleValueHashTable,
            protocol_message::{
                CommonHeader,
                ProtocolMessageKind,
                ReqRspMessage,
                dht::{
                    LHTInput,
                    StoreOk,
                    StoreReqData,
                },
            },
            routing_table::SingleBucketRT,
            underlay_neighbor_table::InMemoryULNTable,
        },
        runtime::{
            R2KadRuntime,
            testing::TestingUseCaseRuntime,
        },
        use_cases::{
            ContactEvent,
            EventHandler,
            UseCase,
            UseCaseEvent,
        },
    };

    #[test]
    fn test_store_req_at_destination() {
        crate::tests::init();

        let runtime = TestingUseCaseRuntime::default();
        let root_id = NodeId::with_msb(1);
        let routing_table = SingleBucketRT::<20>::new(root_id);
        let uln_table = InMemoryULNTable::new();

        let sync_context = SyncContext::new(ContextConfig {
            root_id,
            routing_table,
            uln_table,
            insertion_strategy: (),
            runtime,
            vicinity_graph: (),
        });

        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
        dht.start(&sync_context).unwrap();

        let key = NodeId::with_lsb(2);
        let value = LHTInput::from(vec![1, 2, 3]);
        let data = StoreReqData {
            handle: key,
            data: value.clone(),
            last_accessed_ms: None,
        };
        let source_route = SourceRoute::new(root_id, root_id);
        let msg = ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::StoreReq,
                root_id,
                root_id,
                Some(123.into()),
                StateSeqNr::Invalid,
                0,
            ),
            data,
            not_via: None,
            source_route,
        };

        dht.handle_event(
            &sync_context,
            UseCaseEvent::Message(msg.into(), UnderlayNeighborSource::Local),
        )
        .unwrap();

        // Check if value is stored
        let stored_value: Vec<_> = dht.hash_table.fetch(&key).unwrap().collect();
        assert_eq!(stored_value.len(), 1);
        assert_eq!(stored_value[0], value);

        // Check if response is sent
        let output: Vec<_> = sync_context.runtime().broadcast().collect();
        assert_eq!(output.len(), 1);
        if let UseCaseEvent::Message(ProtocolMessage::StoreRsp(rsp), _) = &output[0] {
            assert_eq!(rsp.msg_id(), 123.into());
            assert_eq!(rsp.data.status, Ok(StoreOk::Created));
        } else {
            panic!("Expected StoreRsp, got {:?}", output[0]);
        }
    }

    #[test]
    fn test_garbage_collection() {
        crate::tests::init();

        let now = Instant::now();
        let runtime = Rc::from(R2KadRuntime::default()); // multiple distinct timers required
        runtime.set_current_time(now);

        let root_id = NodeId::with_lsb(1);
        let routing_table = SingleBucketRT::<20>::new(root_id);
        let uln_table = InMemoryULNTable::new();

        let sync_context = SyncContext::new(ContextConfig {
            root_id,
            routing_table,
            uln_table,
            insertion_strategy: (),
            runtime: runtime.clone(),
            vicinity_graph: (),
        });

        let config = DistributedHashTableConfig {
            key_value_timeout: Duration::from_secs(2),
            collect_interval: Duration::from_secs(1),
            ..DistributedHashTableConfig::default()
        };
        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::new(config);
        dht.start(&sync_context).unwrap();

        let key = NodeId::with_lsb(2);
        let value = LHTInput::from(vec![1, 2, 3]);
        dht.hash_table.store(key, value).unwrap();
        dht.hash_table
            .meta_mut(&key)
            .unwrap()
            .access(sync_context.runtime().current_time());

        // value should shouldn't expire instantly
        assert!(dht.hash_table.fetch(&key).is_ok());

        // wait for one second and fire garbage collection timer
        let now = now + Duration::from_secs(1);
        runtime.set_current_time(now);
        while let Some(tid) = runtime.next_timer() {
            dht.handle_event(&sync_context, UseCaseEvent::Timer(tid))
                .unwrap();
        }
        // value should shouldn't expire after one second (but after two)
        assert!(dht.hash_table.fetch(&key).is_ok());

        // key-value pair expires
        println!("EXPIRE HERE >>>");
        let now = now + Duration::from_secs(3);
        runtime.set_current_time(now);

        // fire timer
        // key-value pair should now be evicted
        while let Some(tid) = runtime.next_timer() {
            dht.handle_event(&sync_context, UseCaseEvent::Timer(tid))
                .unwrap();
        }

        // value should be gone
        assert!(dht.hash_table.fetch(&key).is_err());
    }

    #[test]
    fn test_routing_next_hop() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        let runtime = TestingUseCaseRuntime::default();
        let root_id = NodeId::with_lsb(0x01);
        let neighbor_id = NodeId::with_lsb(0x30);
        let destination_id = NodeId::with_lsb(0x20);

        let mut routing_table = SingleBucketRT::<20>::new(root_id);
        routing_table
            .insert(Contact::new(
                Path::from(neighbor_id),
                SafeStateSeqNr::try_from(1).unwrap(),
            ))
            .unwrap();

        let mut uln_table = InMemoryULNTable::new();
        uln_table.insert(
            neighbor_id,
            UnderlayNeighborId {
                interface_id: 1.try_into().unwrap(),
                connection_id: 0.into(),
            },
        );

        let sync_context = SyncContext::new(ContextConfig {
            root_id,
            routing_table,
            uln_table,
            insertion_strategy: (),
            runtime,
            vicinity_graph: (),
        });

        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
        dht.start(&sync_context).unwrap();

        let data = StoreReqData {
            handle: destination_id,
            data: LHTInput::from(vec![1, 2, 3]),
            last_accessed_ms: None,
        };
        let msg = ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::StoreReq,
                root_id,
                destination_id,
                Some(123.into()),
                StateSeqNr::Invalid,
                0,
            ),
            data,
            not_via: None,
            source_route: SourceRoute::new(root_id, root_id),
        };

        dht.handle_event(
            &sync_context,
            UseCaseEvent::Message(msg.into(), UnderlayNeighborSource::Local),
        )
        .unwrap();

        // Check if message is forwarded
        let output: Vec<_> = sync_context.runtime().output().collect();
        assert_eq!(output.len(), 1);
        if let Output::SendToNodeIp(ProtocolMessage::StoreReq(req), node) = &output[0] {
            assert_eq!(req.msg_id(), 123.into());
            assert_eq!(*node, neighbor_id);
            // only the overlay hops: no path to the next overlay hop
            assert_eq!(
                req.source_route.iter().copied().collect::<Vec<_>>(),
                vec![root_id, neighbor_id]
            );
        } else {
            panic!("Expected forwarded StoreReq, got {:?}", output[0]);
        }
    }

    /// Context with one underlay neighbor that is also a contact in the routing table.
    fn context_with_neighbor(
        root_id: NodeId,
        neighbor_id: NodeId,
    ) -> SyncContext<SingleBucketRT<20>, TestingUseCaseRuntime, (), InMemoryULNTable, ()> {
        let mut routing_table = SingleBucketRT::<20>::new(root_id);
        routing_table
            .insert(Contact::new(
                Path::from(neighbor_id),
                SafeStateSeqNr::try_from(1).unwrap(),
            ))
            .unwrap();
        let mut uln_table = InMemoryULNTable::new();
        uln_table.insert(
            neighbor_id,
            UnderlayNeighborId {
                interface_id: 1.try_into().unwrap(),
                connection_id: 0.into(),
            },
        );
        SyncContext::new(ContextConfig {
            root_id,
            routing_table,
            uln_table,
            insertion_strategy: (),
            runtime: TestingUseCaseRuntime::default(),
            vicinity_graph: (),
        })
    }

    fn store_req_to_root(
        root_id: NodeId,
        key: NodeId,
        last_accessed_ms: Option<Age>,
    ) -> ProtocolMessage {
        ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::StoreReq,
                root_id,
                root_id,
                Some(123.into()),
                StateSeqNr::Invalid,
                0,
            ),
            data: StoreReqData {
                handle: key,
                data: LHTInput::from(vec![1, 2, 3]),
                last_accessed_ms,
            },
            not_via: None,
            source_route: SourceRoute::new(root_id, root_id),
        }
        .into()
    }

    #[test]
    fn republishing_a_key_suppresses_further_republishes() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        let root_id = NodeId::with_msb(1);
        let neighbor_id = NodeId::with_msb(2);
        let sync_context = context_with_neighbor(root_id, neighbor_id);
        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
        dht.start(&sync_context).unwrap();

        let key = NodeId::with_lsb(2);
        dht.hash_table
            .store(key, LHTInput::from(vec![1, 2, 3]))
            .unwrap();
        assert!(dht.key_republish_needed(&sync_context, &key));

        dht.republish_key(&sync_context, &key);
        let output: Vec<_> = sync_context.runtime().output().collect();
        let [Output::SendToNodeIp(ProtocolMessage::StoreReq(req), node)] = &output[..] else {
            panic!("Expected one StoreReq to the neighbor, got {output:?}");
        };
        assert_eq!(*node, neighbor_id);
        assert!(
            req.data.last_accessed_ms.is_some(),
            "republish expects no response"
        );
        assert!(!dht.key_republish_needed(&sync_context, &key));
    }

    #[test]
    fn received_stores_suppress_republishes() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        let root_id = NodeId::with_msb(1);
        let sync_context = context_with_neighbor(root_id, NodeId::with_msb(2));
        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
        dht.start(&sync_context).unwrap();

        // republish of another replica (fire and forget) and store of the publisher
        for (key, last_accessed_ms) in [
            (NodeId::with_lsb(2), Some(Age::from(1000))),
            (NodeId::with_lsb(3), None),
        ] {
            dht.handle_event(
                &sync_context,
                UseCaseEvent::Message(
                    store_req_to_root(root_id, key, last_accessed_ms),
                    UnderlayNeighborSource::Local,
                ),
            )
            .unwrap();
            assert!(dht.hash_table.fetch(&key).is_ok());
            assert!(
                !dht.key_republish_needed(&sync_context, &key),
                "republish of {key} not suppressed"
            );
        }
    }

    #[test]
    fn keys_are_replicated_only_at_closer_contacts() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        let root_id = NodeId::with_lsb(0x01);
        let closer_id = NodeId::with_lsb(0x21);
        let farther_id = NodeId::with_msb(1);
        let key = NodeId::with_lsb(0x20);

        for (contact_id, replicated) in [(farther_id, false), (closer_id, true)] {
            let sync_context = context_with_neighbor(root_id, contact_id);
            let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
            dht.start(&sync_context).unwrap();
            dht.hash_table
                .store(key, LHTInput::from(vec![1, 2, 3]))
                .unwrap();

            let contact =
                Contact::new(Path::from(contact_id), SafeStateSeqNr::try_from(1).unwrap());
            dht.handle_event(
                &sync_context,
                UseCaseEvent::Contact(Box::new(ContactEvent::New(contact))),
            )
            .unwrap();

            let output: Vec<_> = sync_context.runtime().output().collect();
            if replicated {
                let [Output::SendToNodeIp(ProtocolMessage::StoreReq(req), node)] = &output[..]
                else {
                    panic!("Expected one StoreReq to {contact_id}, got {output:?}");
                };
                assert_eq!(*node, contact_id);
                assert_eq!(*req.dest_id(), contact_id);
            } else {
                assert!(
                    output.is_empty(),
                    "replicated at farther contact: {output:?}"
                );
            }
        }
    }

    fn context_with_contacts<const K: usize>(
        root_id: NodeId,
        contacts: &[NodeId],
    ) -> SyncContext<SingleBucketRT<K>, TestingUseCaseRuntime, (), InMemoryULNTable, ()> {
        let mut routing_table = SingleBucketRT::<K>::new(root_id);
        for contact in contacts {
            routing_table
                .insert(Contact::new(
                    Path::from(*contact),
                    SafeStateSeqNr::try_from(1).unwrap(),
                ))
                .unwrap();
        }
        SyncContext::new(ContextConfig {
            root_id,
            routing_table,
            uln_table: InMemoryULNTable::new(),
            insertion_strategy: (),
            runtime: TestingUseCaseRuntime::default(),
            vicinity_graph: (),
        })
    }

    #[test]
    fn replicas_are_not_handed_over_to_closer_contacts() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        // the root holds a replica: a contact is closer to the key than the root
        let root_id = NodeId::with_lsb(0x01);
        let closest_id = NodeId::with_lsb(0x21);
        let new_id = NodeId::with_lsb(0x22);
        let key = NodeId::with_lsb(0x20);
        let sync_context = context_with_contacts::<20>(root_id, &[closest_id, new_id]);
        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
        dht.start(&sync_context).unwrap();
        dht.hash_table
            .store(key, LHTInput::from(vec![1, 2, 3]))
            .unwrap();

        let contact = Contact::new(Path::from(new_id), SafeStateSeqNr::try_from(1).unwrap());
        dht.handle_event(
            &sync_context,
            UseCaseEvent::Contact(Box::new(ContactEvent::New(contact))),
        )
        .unwrap();

        let output: Vec<_> = sync_context.runtime().output().collect();
        assert!(output.is_empty(), "replica handed over: {output:?}");
    }

    #[test]
    fn only_replica_nodes_republish() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        // with k = 6, the 4 closest nodes to the key store it
        let root_id = NodeId::with_lsb(0x28);
        let key = NodeId::with_lsb(0x20);
        let closer = [0x21, 0x22, 0x23, 0x24].map(NodeId::with_lsb);

        for (closer_contacts, republished) in [(3, true), (4, false)] {
            let sync_context = context_with_contacts::<6>(root_id, &closer[..closer_contacts]);
            let mut dht = DistributedHashTable::<_, SingleValueHashTable, 6>::default();
            dht.start(&sync_context).unwrap();
            dht.hash_table
                .store(key, LHTInput::from(vec![1, 2, 3]))
                .unwrap();
            let now = sync_context.runtime().current_time();
            dht.hash_table.meta_mut(&key).unwrap().access(now);

            dht.garbage_collection(&sync_context);

            let republishes = sync_context
                .runtime()
                .output()
                .filter(|output| {
                    matches!(
                        output,
                        Output::SendToNodeIp(ProtocolMessage::StoreReq(_), _)
                    )
                })
                .count();
            if republished {
                assert_eq!(
                    republishes, closer_contacts,
                    "republish to the other replicas"
                );
            } else {
                assert_eq!(
                    republishes, 0,
                    "republished by a node that is no replica node"
                );
                assert!(dht.hash_table.fetch(&key).is_ok(), "kept until it expires");
            }
        }
    }

    #[test]
    fn closest_node_responds_to_the_requester_and_replicates() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        // the contact is farther from the key than this node
        let root_id = NodeId::with_lsb(0x21);
        let contact_id = NodeId::with_msb(1);
        let requester = NodeId::with_msb(2);
        let key = NodeId::with_lsb(0x20);
        let sync_context = context_with_neighbor(root_id, contact_id);
        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
        dht.start(&sync_context).unwrap();

        let mut req = store_req_to_root(requester, key, None);
        if let ProtocolMessage::StoreReq(req) = &mut req {
            req.common_header = CommonHeader::new(
                ProtocolMessageKind::StoreReq,
                requester,
                key,
                Some(123.into()),
                StateSeqNr::Invalid,
                0,
            );
        }
        dht.handle_event(&sync_context, UseCaseEvent::NodeIpMessage(req, requester))
            .unwrap();

        assert!(
            dht.hash_table.fetch(&key).is_ok(),
            "stored at the closest node"
        );
        let output: Vec<_> = sync_context.runtime().output().collect();
        let [
            Output::SendToNodeIp(ProtocolMessage::StoreRsp(rsp), rsp_node),
            Output::SendToNodeIp(ProtocolMessage::StoreReq(replica), replica_node),
        ] = &output[..]
        else {
            panic!("Expected a StoreRsp and a replica, got {output:?}");
        };
        assert_eq!(*rsp_node, requester);
        assert_eq!(rsp.msg_id(), 123.into());
        assert_eq!(rsp.data.status, Ok(StoreOk::Created));
        assert_eq!(*replica_node, contact_id);
        assert_eq!(*replica.dest_id(), contact_id);
        assert!(
            replica.data.last_accessed_ms.is_some(),
            "replicas get no response"
        );
    }

    #[test]
    fn closest_node_replicates_to_at_least_four_nodes() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        // the root is closest to the key, followed by the contacts in this order
        let root_id = NodeId::with_lsb(0x21);
        let key = NodeId::with_lsb(0x20);
        let contacts = [0x22, 0x24, 0x28, 0x30, 0x60].map(NodeId::with_lsb);
        let mut routing_table = SingleBucketRT::<6>::new(root_id);
        for contact in contacts {
            routing_table
                .insert(Contact::new(
                    Path::from(contact),
                    SafeStateSeqNr::try_from(1).unwrap(),
                ))
                .unwrap();
        }
        let sync_context = SyncContext::new(ContextConfig {
            root_id,
            routing_table,
            uln_table: InMemoryULNTable::new(),
            insertion_strategy: (),
            runtime: TestingUseCaseRuntime::default(),
            vicinity_graph: (),
        });
        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 6>::default();
        dht.start(&sync_context).unwrap();

        // a store of this node, so the response is delivered locally
        dht.handle_event(
            &sync_context,
            UseCaseEvent::NodeIpMessage(store_req_to_root(root_id, key, None), root_id),
        )
        .unwrap();

        // k/2 = 3 is below the lower bound, so 4 nodes store the key:
        // this node and the 3 closest contacts
        let replica_nodes: Vec<_> = sync_context
            .runtime()
            .output()
            .map(|output| match output {
                Output::SendToNodeIp(ProtocolMessage::StoreReq(_), node) => node,
                output => panic!("Expected only replicas, got {output:?}"),
            })
            .collect();
        assert_eq!(replica_nodes, contacts[..3]);
    }

    #[test]
    fn fetch_reqs_are_sent_to_the_nodeip_of_the_next_overlay_hop() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        let root_id = NodeId::with_lsb(0x01);
        let closer_id = NodeId::with_lsb(0x21);
        let requester = NodeId::with_msb(2);
        let key = NodeId::with_lsb(0x20);
        let sync_context = context_with_neighbor(root_id, closer_id);
        let mut dht = DistributedHashTable::<_, SingleValueHashTable, 20>::default();
        dht.start(&sync_context).unwrap();

        let req = ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::FetchReq,
                requester,
                key,
                Some(7.into()),
                StateSeqNr::Invalid,
                0,
            ),
            data: FetchReqData { handle: key },
            not_via: None,
            source_route: SourceRoute::new(requester, Path::from(root_id)),
        };
        dht.handle_event(
            &sync_context,
            UseCaseEvent::NodeIpMessage(req.into(), requester),
        )
        .unwrap();

        let output: Vec<_> = sync_context.runtime().output().collect();
        let [Output::SendToNodeIp(ProtocolMessage::FetchReq(fwd), node)] = &output[..] else {
            panic!("Expected the FetchReq to the next overlay hop, got {output:?}");
        };
        assert_eq!(*node, closer_id);
        assert_eq!(
            fwd.common_header.src_node_id(),
            &requester,
            "the response goes to the requester"
        );
        assert_eq!(
            fwd.source_route.iter().copied().collect::<Vec<_>>(),
            vec![root_id, closer_id]
        );
    }
}
