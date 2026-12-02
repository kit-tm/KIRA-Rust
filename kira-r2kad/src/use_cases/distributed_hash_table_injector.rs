use core::time::Duration;
use std::{
    collections::{
        HashMap,
        hash_map::Entry::Occupied,
    },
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
        NodeId,
        Nonce,
        ProtocolMessage,
        ProtocolMessageKind,
        RoutingTable,
        ULNState,
        ULNTable,
        UnderlayNeighborId,
        dht,
        dht::DEFAULT_TIMEOUT,
        protocol_message::dht::{
            FetchReqData,
            LHTInput,
            StoreReqData,
        },
    },
    use_cases::{
        EventHandler,
        FetchInjectData,
        InjectionMessageData,
        OneshotInjectMessageCallback,
        StoreInjectData,
        TimerId,
        UseCase,
        UseCaseContext,
        UseCaseEvent,
        UseCaseRuntime,
        UseCaseState,
        inject_messages::{
            InjectionResult,
            errors::InjectMessageError,
        },
    },
};

/// Default number of seconds between two attempts to restore an existing value.
pub const DEFAULT_PERIODIC_RESTORE: Duration = Duration::from_hours(1);

/// Configuration options for the [DistributedHashTableInjector].
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct DistributedHashTableInjectorConfig {
    /// The duration between periodic restore operations.
    pub periodic_restore: Duration,

    /// Timeout duration of StoreReqs
    pub store_timeout: Duration,

    /// Timeout duration of FetchReqs
    pub fetch_timeout: Duration,
}

impl Default for DistributedHashTableInjectorConfig {
    /// Returns a new instance of the [DistributedHashTableInjectorConfig]
    /// initialized with the [DEFAULT_PERIODIC_RESTORE].
    ///
    /// # Example
    ///
    /// ```
    /// use kira_r2kad::use_cases::distributed_hash_table_injector::{
    ///     DistributedHashTableInjectorConfig,
    ///     DEFAULT_PERIODIC_RESTORE,
    /// };
    /// use kira_r2kad::domain::dht::DEFAULT_TIMEOUT;
    ///
    /// let config = DistributedHashTableInjectorConfig::default();
    ///
    /// assert_eq!(config.periodic_restore, DEFAULT_PERIODIC_RESTORE);
    /// assert_eq!(config.store_timeout, DEFAULT_TIMEOUT);
    /// assert_eq!(config.fetch_timeout, DEFAULT_TIMEOUT);
    /// ```
    fn default() -> Self {
        Self {
            periodic_restore: DEFAULT_PERIODIC_RESTORE,
            store_timeout: DEFAULT_TIMEOUT,
            fetch_timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Information about the pending response to a request.
#[derive(Debug, Eq, PartialEq, Clone)]
pub struct RequestState {
    response_kind: ProtocolMessageKind,
    response_hook: ResponseHook,
}

#[derive(Debug, Eq, PartialEq, Clone)]
enum ResponseHook {
    RegisterStoreRsp {
        payload: StoreReqData<LHTInput>, // for periodic restore
        restore: bool,
    },
    RegisterFetchRsp,
}

#[derive(Debug, Display, Eq, PartialEq, Clone)]
pub enum TimerHook {
    #[display("Timeout: StoreReq")]
    TimeoutStoreReq(Nonce),
    #[display("Timeout: FetchReq")]
    TimeoutFetchReq(Nonce),
    #[display("Periodic Restore")]
    PeriodicRestore(StoreReqData<LHTInput>),
}

/// Represents the state of the [DistributedHashTableInjector] UseCase.
///
/// # Enum Variants
///
/// - `Initialized`: Initial state.
/// - `Running`: State when the UseCase is running.
/// - `Error`: Error state.
#[derive(Debug, PartialEq, Eq, Clone, Default)]
pub enum DHTInjectorState {
    #[default]
    Initialized,
    Running {
        timer_hooks: HashMap<TimerId, TimerHook>,
        pending_reqs: HashMap<Nonce, RequestState>,
    },
    Error,
}

/// The [UseCase] handles incoming [InjectMessage] events related
/// to the *Distributed Hash Table* (DHT).
///
/// The [UseCase] provides the following functionality of the DHT:
///
/// 1. **Periodic Restore**:
///    Periodically restores key-value pairs to keep them stored in the DHT.
///    The duration is configurable: [`periodic_restore`].
/// 2. **Key-based routing**:
///    Sends [StoreReq] and [FetchReq] for a key to the NodeIP of the contact closest to the key.
///    The node closest to the key responds and replicates stored key-value pairs
///    (see [DistributedHashTable]).
///
/// The [DistributedHashTable] is performing the handling of incoming [StoreReq] and [FetchReq].
///
/// # Generics
///
/// - `C`: [UseCaseContext] in which the UseCase is running in.
///
/// [InjectMessage]: UseCaseEvent::InjectMessage
/// [`periodic_restore`]: DistributedHashTableInjectorConfig::periodic_restore
/// [StoreReq]: ProtocolMessage::StoreReq
/// [FetchReq]: ProtocolMessage::FetchReq
/// [DistributedHashTable]: super::distributed_hash_table::DistributedHashTable
#[derive(Debug)]
pub struct DistributedHashTableInjector<C, const BUCKET_SIZE: usize> {
    _c: PhantomData<C>,
    state: DHTInjectorState,
    config: DistributedHashTableInjectorConfig,

    // avoid cloning: store the callbacks centrally.
    callbacks: HashMap<Nonce, OneshotInjectMessageCallback>,
}

impl UseCaseState for DHTInjectorState {
    fn is_error(&self) -> bool {
        matches!(self, Self::Error)
    }
}

impl<C, const BUCKET_SIZE: usize> DistributedHashTableInjector<C, BUCKET_SIZE> {
    /// Creates a new instance of [DistributedHashTableInjector].
    ///
    /// # Arguments
    ///
    /// * `config` - The configuration for the [DistributedHashTableInjector].
    ///
    /// # Returns
    ///
    /// A new instance of [DistributedHashTableInjector].
    pub fn new(config: DistributedHashTableInjectorConfig) -> Self {
        Self {
            _c: PhantomData,
            state: DHTInjectorState::default(),
            config,
            callbacks: HashMap::default(),
        }
    }
}

impl<C, const BUCKET_SIZE: usize> Default for DistributedHashTableInjector<C, BUCKET_SIZE> {
    fn default() -> Self {
        Self::new(DistributedHashTableInjectorConfig::default())
    }
}

impl<C, const BUCKET_SIZE: usize> DistributedHashTableInjector<C, BUCKET_SIZE> {
    fn send_inject_result(
        &self,
        result: InjectionResult,
        callback: OneshotInjectMessageCallback,
    ) -> Result<(), InjectMessageError> {
        callback.send(result).map_err(|e| {
            log::error!(target: "distributed_hash_table", "failed to send inject result: {e:#?}");

            InjectMessageError::SendResultFailed
        })
    }

    fn generate_distinct_nonce(&self) -> Nonce {
        let DHTInjectorState::Running { pending_reqs, .. } = &self.state else {
            panic!("DistributedHashTableInjector should be running");
        };

        loop {
            let nonce = Nonce::random();
            if !pending_reqs.contains_key(&nonce) {
                break nonce;
            }
        }
    }
}

impl<C, const BUCKET_SIZE: usize> DistributedHashTableInjector<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
{
    #[allow(clippy::too_many_arguments)]
    fn register_pending_req(
        &mut self,
        context: &C,
        destination: NodeId,
        expected_nonce: Nonce,
        expected_kind: ProtocolMessageKind,
        timeout: Duration,
        timeout_hook: TimerHook,
        response_hook: ResponseHook,
    ) {
        let DHTInjectorState::Running {
            timer_hooks,
            pending_reqs,
            ..
        } = &mut self.state
        else {
            panic!("DistributedHashTable should be running");
        };

        tracing::debug!(
            target: "distributed_hash_table",
            %destination,
            %expected_nonce,
            %expected_kind,
            timeout_ms = timeout.as_millis(),
            "register pending request",
        );

        pending_reqs.insert(
            expected_nonce,
            RequestState {
                response_kind: expected_kind,
                response_hook,
            },
        );

        // set timeout timer
        let timeout_timer_id = context.runtime().register_rand_request_timer(timeout);
        timer_hooks.insert(timeout_timer_id, timeout_hook);
    }

    fn register_periodic_restore(&mut self, context: &C, payload: StoreReqData<LHTInput>) {
        let DHTInjectorState::Running { timer_hooks, .. } = &mut self.state else {
            panic!("DistributedHashTable should be running");
        };

        tracing::trace!(
            target: "distributed_hash_table",
            key = %payload.handle,
            data = ?payload.data.deref(),
            "Registering data for periodic restore",
        );

        let timeout_timer_id = context
            .runtime()
            .register_rand_deferrable_timer(self.config.periodic_restore);
        timer_hooks.insert(timeout_timer_id, TimerHook::PeriodicRestore(payload));
    }
}

impl<C, const BUCKET_SIZE: usize> DistributedHashTableInjector<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
{
    /// Sends a store of the key-value pair to the node closest to the key, which responds
    /// and replicates it.
    #[instrument(
        level = Level::DEBUG,
        target = "distributed_hash_table",
        skip(self, context),
    )]
    fn init_store(
        &mut self,
        context: &C,
        handle: NodeId,
        data: LHTInput,
        restore: bool,
        nonce: Nonce,
    ) {
        let payload = StoreReqData {
            handle,
            data,
            last_accessed_ms: None,
        };
        let req = dht::construct_dht_msg(
            context,
            ProtocolMessageKind::StoreReq,
            nonce,
            handle,
            payload.clone(),
        );
        let next_hop = dht::next_overlay_hop(context, &handle);
        tracing::trace!(target: "distributed_hash_table", %next_hop, "Sending StoreReq");
        dht::send_to_node(context, req, next_hop);

        self.register_pending_req(
            context,
            handle,
            nonce,
            ProtocolMessageKind::StoreRsp,
            self.config.store_timeout,
            TimerHook::TimeoutStoreReq(nonce),
            ResponseHook::RegisterStoreRsp { payload, restore },
        );
    }

    #[instrument(
        level = Level::DEBUG,
        target = "distributed_hash_table",
        skip(self, context),
    )]
    fn init_fetch_req(&mut self, context: &C, handle: NodeId, nonce: Nonce) {
        let req = dht::construct_dht_msg(
            context,
            ProtocolMessageKind::FetchReq,
            nonce,
            handle,
            FetchReqData { handle },
        );
        let next_hop = dht::next_overlay_hop(context, &handle);
        tracing::trace!(target: "distributed_hash_table", %next_hop, "Sending FetchReq");
        dht::send_to_node(context, req, next_hop);

        self.register_pending_req(
            context,
            handle,
            nonce,
            ProtocolMessageKind::FetchRsp,
            self.config.fetch_timeout,
            TimerHook::TimeoutFetchReq(nonce),
            ResponseHook::RegisterFetchRsp,
        );
    }

    #[instrument(
        level = Level::DEBUG,
        target = "distributed_hash_table",
        skip(self, context),
    )]
    fn handle_response(
        &mut self,
        context: &C,
        response_hook: ResponseHook,
        answered_message: ProtocolMessage,
    ) -> Result<(), InjectMessageError> {
        let nonce = answered_message
            .msg_id()
            .expect("RPC response message have a message-id");

        match (response_hook, answered_message) {
            (
                ResponseHook::RegisterStoreRsp { payload, restore },
                answered_message @ ProtocolMessage::StoreRsp(_),
            ) => {
                // no callback on periodic restore
                let Some(callback) = self.callbacks.remove(&nonce) else {
                    return Ok(());
                };
                // relay response
                self.send_inject_result(
                    InjectionResult::Answered(Box::new(answered_message)),
                    callback,
                )?;

                if restore {
                    self.register_periodic_restore(context, payload);
                }
            }
            (ResponseHook::RegisterFetchRsp, answered_message @ ProtocolMessage::FetchRsp(_)) => {
                let Some(callback) = self.callbacks.remove(&nonce) else {
                    tracing::warn!(
                        target: "distributed_hash_table",
                        %nonce,
                        "No callback for FetchReq registered",
                    );
                    return Ok(());
                };

                self.send_inject_result(
                    InjectionResult::Answered(Box::new(answered_message)),
                    callback,
                )?;
            }
            _ => unreachable!("Response Hook and Message Kind were previously validated"),
        }

        Ok(())
    }
}

impl<C, const BUCKET_SIZE: usize> EventHandler for DistributedHashTableInjector<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
{
    type Context = C;
    type Error = InjectMessageError;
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
        context: &Self::Context,
        event: UseCaseEvent,
    ) -> Result<Self::Value, Self::Error> {
        match (event, &mut self.state) {
            // ========== InjectMessage - Store ==========
            (
                UseCaseEvent::InjectMessage(
                    nonce,
                    InjectionMessageData::Store(
                        StoreInjectData {
                            handle,
                            data,
                            restore,
                        },
                        callback,
                    ),
                ),
                DHTInjectorState::Running { .. },
            ) => {
                let nonce = nonce.unwrap_or_else(|| self.generate_distinct_nonce());

                self.callbacks.insert(nonce, callback);
                self.init_store(context, handle, data, restore, nonce);
            }
            // ========== InjectMessage - Fetch ==========
            (
                UseCaseEvent::InjectMessage(
                    nonce,
                    InjectionMessageData::Fetch(FetchInjectData { handle }, callback),
                ),
                _,
            ) => {
                let nonce = nonce.unwrap_or_else(|| self.generate_distinct_nonce());

                self.callbacks.insert(nonce, callback);
                self.init_fetch_req(context, handle, nonce);
            }
            // ========== Handle Responses ==========
            (
                // from the responding node or this node
                UseCaseEvent::NodeIpMessage(
                    // for efficiency and to prohibit nonce colliding
                    message @ (ProtocolMessage::StoreRsp(_) | ProtocolMessage::FetchRsp(_)),
                    _,
                )
                | UseCaseEvent::Message(
                    message @ (ProtocolMessage::StoreRsp(_) | ProtocolMessage::FetchRsp(_)),
                    _,
                ),
                DHTInjectorState::Running { pending_reqs, .. },
            ) => {
                // FIND CORRESPONDING PENDING REQUEST
                let nonce = message
                    .msg_id()
                    .expect("RPC response message have a message-id");
                let Occupied(req_state_entry) = pending_reqs.entry(nonce) else {
                    /*tracing::trace!(
                        target: "distributed_hash_table",
                        %nonce,
                        response = ?message,
                        "received unexpected Response",
                    );*/
                    return Ok(());
                };
                let expected_response_kind = req_state_entry.get().response_kind;
                if message.kind() != expected_response_kind {
                    tracing::trace!(
                        target: "distributed_hash_table",
                        %nonce,
                        expected_kind = ?expected_response_kind,
                        kind = ?message.kind(),
                        "received unexpected response kind",
                    );
                    return Ok(());
                }

                // HANDLE RESPONSE
                let state = req_state_entry.remove();
                self.handle_response(context, state.response_hook, message)?;
            }
            // ========== Handle Timers ==========
            (
                UseCaseEvent::Timer(ref id),
                DHTInjectorState::Running {
                    timer_hooks,
                    pending_reqs,
                    ..
                },
            ) => {
                match timer_hooks.remove(id) {
                    Some(
                        timeout_hook @ (TimerHook::TimeoutStoreReq(nonce)
                        | TimerHook::TimeoutFetchReq(nonce)),
                    ) => {
                        // timeout timer still fires if successfully completed request
                        if let Some(req) = pending_reqs.remove(&nonce) {
                            // TODO: log warning if periodic restore timed out

                            tracing::debug!(
                                target: "distributed_hash_table",
                                %nonce,
                                kind=%timeout_hook,
                                request=?req,
                                "Request timed out",
                            );
                            if let Some(callback) = self.callbacks.remove(&nonce) {
                                self.send_inject_result(InjectionResult::Timeout, callback)?;
                            }
                        } else {
                            debug_assert!(
                                self.callbacks.remove(&nonce).is_none(),
                                "orphan callback left over"
                            );
                        }
                    }
                    Some(TimerHook::PeriodicRestore(payload)) => {
                        let StoreReqData {
                            handle, ref data, ..
                        } = payload;
                        let nonce = self.generate_distinct_nonce();
                        self.init_store(context, handle, data.clone(), false, nonce);
                        // schedule restore immediately to restore the value if the request timed out
                        self.register_periodic_restore(context, payload);
                    }
                    None => {}
                };
            }
            _ => {}
        }

        Ok(())
    }
}

impl<C, const BUCKET_SIZE: usize> UseCase for DistributedHashTableInjector<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
{
    type State = DHTInjectorState;

    fn start(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
        self.state = DHTInjectorState::Running {
            timer_hooks: HashMap::default(),
            pending_reqs: HashMap::default(),
        };

        Ok(())
    }

    fn state(&self) -> &Self::State {
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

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
            UnderlayNeighborSource,
            protocol_message::{
                CommonHeader,
                ProtocolMessageKind,
                ReqRspMessage,
                dht::{
                    FetchRspData,
                    LHTInput,
                    StoreOk,
                    StoreRspData,
                },
                wire::WireFormatMessage as _,
            },
            routing_table::SingleBucketRT,
            underlay_neighbor_table::InMemoryULNTable,
        },
        runtime::testing::TestingUseCaseRuntime,
        use_cases::{
            EventHandler,
            UseCase,
            UseCaseEvent,
        },
    };

    #[test]
    fn test_store_injection_lifecycle() {
        let _clock = crate::tests::TestClock::new();
        crate::tests::init();

        let runtime = TestingUseCaseRuntime::default();
        let root_id = NodeId::with_lsb(1);
        let neighbor_id = NodeId::with_lsb(2);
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

        let mut injector = DistributedHashTableInjector::<_, 20>::default();
        injector.start(&sync_context).unwrap();

        let handle = neighbor_id;
        let data = LHTInput::from(vec![1, 2, 3]);
        let (tx, mut rx) = mpsc::unbounded_channel();

        let inject_event = UseCaseEvent::InjectMessage(
            Some(Nonce::from(1)),
            InjectionMessageData::Store(
                StoreInjectData {
                    handle,
                    data: data.clone(),
                    restore: true,
                },
                tx,
            ),
        );

        injector.handle_event(&sync_context, inject_event).unwrap();

        // 1. Should have sent the StoreReq to the NodeIP of the contact closest to the key
        let output: Vec<_> = sync_context.runtime().output().collect();
        let [Output::SendToNodeIp(ProtocolMessage::StoreReq(req), node)] = &output[..] else {
            panic!("Expected one StoreReq to a NodeIP, got {output:?}");
        };
        assert_eq!(*node, neighbor_id);
        assert_eq!(*req.dest_id(), handle);
        assert_eq!(req.data.handle, handle);
        assert_eq!(req.data.data, data);
        assert_eq!(
            req.data.last_accessed_ms, None,
            "the publisher expects a response"
        );
        let nonce = req.msg_id();

        // 4. Respond with StoreRsp
        let store_rsp = ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::StoreRsp,
                handle,
                root_id,
                Some(nonce),
                StateSeqNr::Invalid,
                0,
            ),
            data: StoreRspData {
                status: Ok(StoreOk::Created),
            },
            not_via: None,
            source_route: SourceRoute::new(neighbor_id, root_id),
        };

        // from the NodeIP of the closest node
        injector
            .handle_event(
                &sync_context,
                UseCaseEvent::NodeIpMessage(ProtocolMessage::StoreRsp(store_rsp), neighbor_id),
            )
            .unwrap();

        // 5. Callback should have received success
        let result = rx.try_recv().expect("Should have received result");
        if let InjectionResult::Answered(msg) = result {
            assert!(matches!(msg.as_ref(), ProtocolMessage::StoreRsp(_)));
        } else {
            panic!("Expected Answered, got {:?}", result);
        }
    }

    #[test]
    fn test_fetch_injection_lifecycle() {
        crate::tests::init();

        let runtime = TestingUseCaseRuntime::default();
        let root_id = NodeId::with_lsb(1);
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

        let mut injector = DistributedHashTableInjector::<_, 20>::default();
        injector.start(&sync_context).unwrap();

        let handle = NodeId::with_lsb(100);
        let (tx, mut rx) = mpsc::unbounded_channel();

        let inject_event = UseCaseEvent::InjectMessage(
            Some(Nonce::from(2)),
            InjectionMessageData::Fetch(FetchInjectData { handle }, tx),
        );

        injector.handle_event(&sync_context, inject_event).unwrap();

        // 1. Should have sent FetchReq (broadcast because isolated)
        let output: Vec<_> = sync_context.runtime().broadcast().collect();
        assert_eq!(output.len(), 1);
        let nonce = if let UseCaseEvent::Message(ProtocolMessage::FetchReq(req), _) = &output[0] {
            assert_eq!(req.data.handle, handle);
            req.msg_id()
        } else {
            panic!("Expected FetchReq, got {:?}", output[0]);
        };

        // 2. Respond with FetchRsp
        let value = LHTInput::from(vec![1, 2, 3]);
        let fetch_rsp = ReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::FetchRsp,
                handle,
                root_id,
                Some(nonce),
                StateSeqNr::Invalid,
                0,
            ),
            data: FetchRspData {
                data: Ok(vec![value.clone()]),
            },
            not_via: None,
            source_route: SourceRoute::new(handle, root_id),
        };

        injector
            .handle_event(
                &sync_context,
                UseCaseEvent::Message(
                    ProtocolMessage::FetchRsp(fetch_rsp),
                    UnderlayNeighborSource::Local,
                ),
            )
            .unwrap();

        // 3. Callback should have received success
        let result = rx.try_recv().expect("Should have received result");
        if let InjectionResult::Answered(msg) = result {
            if let ProtocolMessage::FetchRsp(rsp) = msg.as_ref() {
                let data = rsp.data.data.as_ref().unwrap();
                assert_eq!(data.len(), 1);
                assert_eq!(data[0], value);
            } else {
                panic!("Expected FetchRsp, got {:?}", msg);
            }
        } else {
            panic!("Expected Answered, got {:?}", result);
        }
    }

    #[test]
    fn test_timeout_handling() {
        crate::tests::init();

        let runtime = TestingUseCaseRuntime::default();
        let root_id = NodeId::with_lsb(1);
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

        let mut injector = DistributedHashTableInjector::<_, 20>::default();
        injector.start(&sync_context).unwrap();

        let handle = NodeId::with_lsb(100);
        let (tx, mut rx) = mpsc::unbounded_channel();

        let inject_event = UseCaseEvent::InjectMessage(
            Some(Nonce::from(3)),
            InjectionMessageData::Fetch(FetchInjectData { handle }, tx),
        );

        injector.handle_event(&sync_context, inject_event).unwrap();

        // Fire timeout timer
        let timer_event = sync_context.runtime().timer();
        injector.handle_event(&sync_context, timer_event).unwrap();

        // Callback should have received timeout
        let result = rx.try_recv().expect("Should have received result");
        assert!(matches!(result, InjectionResult::Timeout));
    }
}
