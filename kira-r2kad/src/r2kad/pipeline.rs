use std::{
    collections::HashMap,
    fmt::Debug,
    ops::Deref,
};

use derive_more::derive::{
    Display,
    Error,
};
use tracing::{
    Level,
    span,
};

use crate::use_cases::{
    EventHandler,
    UseCase,
    UseCaseEvent,
    control_interface::ControlInterface,
    derive_fwd_table_entries::{
        DeriveFwdTableEntries,
        DeriveFwdTableEntriesConfig,
    },
    distributed_hash_table::DistributedHashTable,
    distributed_hash_table_injector::DistributedHashTableInjector,
    explicit_path_management::{
        EPMConfig,
        ExplicitPathManagement,
    },
    failure_handling::FailureHandling,
    forward_protocol_message::ForwardProtocolMessage,
    northbound::NorthboundInterface,
    //inject_messages::InjectMessages,
    overlay_neighborhood_discovery::OverlayNeighborhoodDiscovery,
    path_probing::{
        PathProbing,
        PathProbingConfig,
    },
    precompute_paths_and_path_ids::PrecomputePathIds,
    vicinity_discovery::VicinityDiscovery,
};
use crate::{
    context::UseCaseContext,
    domain::{
        InsertionStrategy,
        NodeId,
        PathSegmentation,
        RoutingTable,
        ULNState,
        ULNTable,
        UnderlayNeighborId,
        UnderlayNeighborSource,
        VicinityGraph,
        dht::ComplexHashTable,
    },
    runtime::UseCaseRuntime,
    use_cases::{
        HandlingResult,
        UseCaseState,
        handle_api::HandleApi,
        handle_contact_update::HandleContactUpdate,
        handle_overlay_discovery::HandleOverlayDiscovery,
    },
};

#[derive(Debug, Clone, Copy)]
pub struct R2KadPipelineConfig {
    //pub benchmark_path: Option<BufWriter<File>>,
    /// How paths to contacts are split into path segments by the forwarding tier.
    ///
    /// Has to match the capabilities of the forwarding tables in use
    /// and has to be the same on all nodes of the network.
    pub path_segmentation: PathSegmentation,
    /// Whether key-based routing is installed in the forwarding tier (default).
    pub key_routing: bool,
}

impl Default for R2KadPipelineConfig {
    fn default() -> Self {
        Self {
            path_segmentation: PathSegmentation::default(),
            key_routing: true,
        }
    }
}

// NOTE: in the future this can be refactored into a trait
//     to allow "custom" pipeline creations
#[derive(Debug)]
pub struct R2KadPipeline<C, const BUCKET_SIZE: usize> {
    derive_forwarding_tables: DeriveFwdTableEntries<C, BUCKET_SIZE>,
    control_interface: ControlInterface<C, BUCKET_SIZE>,
    distributed_hash_table: DistributedHashTable<C, ComplexHashTable, BUCKET_SIZE>,
    distributed_hash_table_injector: DistributedHashTableInjector<C, BUCKET_SIZE>,
    explicit_path_management: ExplicitPathManagement<C, BUCKET_SIZE>,
    failure_handling: FailureHandling<C, BUCKET_SIZE>,
    forward_message: ForwardProtocolMessage<C, BUCKET_SIZE>,
    handle_api: HandleApi<C>,
    northbound: NorthboundInterface<C, BUCKET_SIZE>,
    contact_update: HandleContactUpdate<C, BUCKET_SIZE>,
    overlay_disc: HandleOverlayDiscovery<C, BUCKET_SIZE>,
    //inject_messages: InjectMessages<C, IRS, BUCKET_SIZE>,
    on_disc: OverlayNeighborhoodDiscovery<C, BUCKET_SIZE>,
    path_probing: PathProbing<C, BUCKET_SIZE>,
    precomputation: PrecomputePathIds<C, BUCKET_SIZE>,
    vicinity_disc: VicinityDiscovery<C, BUCKET_SIZE>,
}

impl<C, const BUCKET_SIZE: usize> R2KadPipeline<C, BUCKET_SIZE> {
    pub fn new(config: R2KadPipelineConfig) -> Self {
        let segmentation = config.path_segmentation;
        let derive_forwarding_tables = DeriveFwdTableEntries::new(DeriveFwdTableEntriesConfig {
            segmentation,
            key_routing: config.key_routing,
            ..Default::default()
        });
        let distributed_hash_table: DistributedHashTable<_, ComplexHashTable, BUCKET_SIZE> =
            DistributedHashTable::default();
        let distributed_hash_table_injector = DistributedHashTableInjector::default();
        let explicit_path_management = ExplicitPathManagement::new(EPMConfig {
            segmentation,
            ..Default::default()
        });
        let failure_handling = FailureHandling::new(Default::default());
        let forward_message = ForwardProtocolMessage::default();
        let handle_api = HandleApi::default();
        let northbound = NorthboundInterface::default();
        let contact_update = HandleContactUpdate::default();
        let overlay_disc = HandleOverlayDiscovery::default();
        let on_disc = OverlayNeighborhoodDiscovery::<_, BUCKET_SIZE>::new(Default::default());
        let vicinity_disc = VicinityDiscovery::default();

        let path_probing = PathProbing::new(PathProbingConfig {
            segmentation,
            ..Default::default()
        });
        let precomputation = PrecomputePathIds::default();

        //let mut inject_messages = if let Some(injection_sender) = injection_sender.as_ref() {
        //    let mut inject_messages =
        //        InjectMessages::new(injection_sender.clone());
        //    if let Err(e) = inject_messages.start(&context) {
        //        log::error!("Failed to start inject messages UseCase: {}", e);
        //        return;
        //    }
        //    Some(inject_messages)
        //} else {
        //    None
        //};

        Self {
            derive_forwarding_tables,
            control_interface: ControlInterface::default(),
            distributed_hash_table,
            distributed_hash_table_injector,
            explicit_path_management,
            failure_handling,
            forward_message,
            handle_api,
            northbound,
            contact_update,
            overlay_disc,
            //inject_messages,
            on_disc,
            path_probing,
            precomputation,
            vicinity_disc,
        }
    }
}

impl<C, const BUCKET_SIZE: usize> Default for R2KadPipeline<C, BUCKET_SIZE> {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

#[derive(Debug, Display, Error)]
#[display("Some use case is in error state")]
pub struct UseCaseStateError;

#[derive(Debug, Display, Error)]
#[display("Some use case did not start up successfully")]
pub struct UseCaseStartupError;

impl<C, const BUCKET_SIZE: usize> R2KadPipeline<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
    C::UnderlayNeighborTable: ULNTable
        + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>
        + std::fmt::Debug,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE> + std::fmt::Debug,
    C::InsertionStrategy: InsertionStrategy<C::RoutingTable, C::UnderlayNeighborTable, BUCKET_SIZE>,
    C::VicinityGraph: VicinityGraph + Debug,
{
    pub fn startup(&mut self, context: &C) -> Result<(), UseCaseStartupError> {
        // Initialize the Use Cases

        if let Err(e) = self.forward_message.start(context) {
            log::error!("Failed to start forwarding UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.on_disc.start(context) {
            log::error!("Failed to start overlay neighbor discovery UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.vicinity_disc.start(context) {
            log::error!("Failed to start overlay neighbor discovery UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.path_probing.start(context) {
            log::error!("Failed to start path probing UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.derive_forwarding_tables.start(context) {
            log::error!("Failed to start path probing UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.failure_handling.start(context) {
            log::error!("Failed to start failure handling UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.precomputation.start(context) {
            log::error!("Failed to start precomputation: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.explicit_path_management.start(context) {
            log::error!("Failed to start explicit path management: {e}");
        }

        if let Err(e) = self.northbound.start(context) {
            log::error!("Failed to start northbound interface UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        if let Err(e) = self.distributed_hash_table.start(context) {
            log::error!("Failed to start distributed hash table UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        //    if let Err(e) = self.inject_messages.start(context) {
        //        log::error!("Failed to start inject messages UseCase: {}", e);
        //        return Err(UseCaseStartupError);
        //    }

        if let Err(e) = self.distributed_hash_table_injector.start(context) {
            log::error!("Failed to start distributed hash table injector UseCase: {e}");
            return Err(UseCaseStartupError);
        }

        Ok(())
    }

    pub fn process_event(
        &mut self,
        context: &C,
        event: UseCaseEvent,
    ) -> Result<(), UseCaseStateError> {
        let _span = match &event {
            UseCaseEvent::Message(message, _) => {
                let nonce = match message.msg_id() {
                    Some(nonce) => nonce.to_string(),
                    None => "None".to_string(),
                };
                span!(target: "r2kad", Level::INFO, "event", "type" = "Message", %nonce, source = %message.source(), details = ?message)
            }
            UseCaseEvent::NodeIpMessage(message, sender) => {
                let nonce = match message.msg_id() {
                    Some(nonce) => nonce.to_string(),
                    None => "None".to_string(),
                };
                span!(target: "r2kad", Level::INFO, "event", "type" = "NodeIpMessage", %nonce, %sender, details = ?message)
            }
            UseCaseEvent::UnderlayUpdate(event) => {
                span!(target: "r2kad", Level::INFO, "event", "type" = "UnderlayUpdate", details = ?event)
            }
            UseCaseEvent::Contact(event) => {
                span!(target: "r2kad", Level::INFO, "event", "type" = "Contact", details = ?event)
            }
            UseCaseEvent::InjectMessage(nonce, _) => {
                span!(target: "r2kad", Level::INFO, "event", "type" = "InjectMessage", nonce = ?nonce)
            }
            UseCaseEvent::API(event) => {
                span!(target: "r2kad", Level::INFO, "event", "type" = "API", details = ?event)
            }
            UseCaseEvent::Vicinity(event) => {
                span!(target: "r2kad", Level::INFO, "event", "type" = "Vicinity", details = ?event)
            }
            UseCaseEvent::Timer(id) => {
                span!(target: "r2kad", Level::INFO, "event", "type" = "Timer", %id)
            }
            UseCaseEvent::Northbound(request) => {
                span!(target: "r2kad", Level::DEBUG, "event", "type" = "Northbound", details = ?request)
            }
            UseCaseEvent::DroppedPacket(dropped) => {
                span!(target: "r2kad", Level::INFO, "event", "type" = "DroppedPacket", details = ?dropped)
            }
        }
        .entered();

        // A message received on an interface that is down was sent before the link failed.
        // It must not create or refresh any state, e.g., a contact over the failed link.
        if let UseCaseEvent::Message(message, UnderlayNeighborSource::UnderlayNeighbor(ulnid)) =
            &event
            && !self.vicinity_disc.is_interface_up(ulnid.interface_id)
        {
            log::debug!(target: "r2kad", "Dismissing {:?} from {} received on interface {} that is down", message.kind(), message.source(), ulnid.interface_id);
            return Ok(());
        }

        // Messages to the NodeIP of this node (via the forwarding tier) are DHT messages
        // between overlay hops: they carry no information about paths or contacts.
        if let UseCaseEvent::NodeIpMessage(..) = &event {
            if let Err(e) = self
                .distributed_hash_table
                .handle_event(context, event.clone())
            {
                log::error!("Distributed Hash Table returned error handling message: {e}");
            }
            if let Err(e) = self
                .distributed_hash_table_injector
                .handle_event(context, event)
            {
                log::error!("Injecting DHT Messages returned error handling message: {e}");
            }
            return Ok(());
        }

        // Setup paths before we forward them to setup paths on intermediate nodes too
        match self
            .explicit_path_management
            .handle_event(context, event.clone())
        {
            Err(e) => log::error!("Explicit path management returned error handling message: {e}"),
            Ok(HandlingResult::Handled) => return Ok(()), /* Skip delegation to other use cases, since path-setup/-teardown is complete */
            Ok(HandlingResult::NotHandled) => { /* Delegate event to use cases */ }
        }

        // Some precomputation to perform actions and delegate which are common tasks
        match self.forward_message.handle_event(context, event.clone()) {
            Err(e) => {
                log::error!("Forwarding protocol message returned error handling message: {e}")
            }
            Ok(HandlingResult::Handled) => return Ok(()), /* Skip delegation to other use cases */
            Ok(HandlingResult::NotHandled) => { /* Delegate event to use cases  */ }
        }
        if let Err(e) = self.overlay_disc.handle_event(context, event.clone()) {
            log::error!("Handling overlay discovery failed: {e}");
        }
        if let Err(e) = self.contact_update.handle_event(context, event.clone()) {
            log::error!("Handling contact update failed: {e}");
        }

        // Actual use cases
        if let Err(e) = self.failure_handling.handle_event(context, event.clone()) {
            log::error!("Failure handling returned error handling message: {e}");
        }
        if let Err(e) = self.on_disc.handle_event(context, event.clone()) {
            log::error!("Overlay Neighborhood Discovery returned error handling message: {e}");
        }
        if let Err(e) = self.vicinity_disc.handle_event(context, event.clone()) {
            log::error!("Vicinity Discovery returned error handling message: {e}");
        }
        if let Err(e) = self.path_probing.handle_event(context, event.clone()) {
            log::error!("Path Probing returned error handling message: {e}");
        }
        if let Err(e) = self
            .derive_forwarding_tables
            .handle_event(context, event.clone())
        {
            log::error!("DeriveFwdEntries returned error handling message: {e}");
        }
        if self
            .precomputation
            .handle_event(context, event.clone())
            .is_err()
        {
            log::error!("Precomputation returned error handling message");
        }
        if let Err(e) = self
            .distributed_hash_table
            .handle_event(context, event.clone())
        {
            log::error!("Distributed Hash Table returned error handling message: {e}");
        }
        //if let Some(Err(e)) = self
        //    .inject_messages
        //    .as_mut()
        //    .map(|use_case| use_case.handle_event(context, event.clone()))
        //{
        //    log::error!("Injecting Messages returned error handling message: {}", e);
        //}
        if let Err(e) = self
            .distributed_hash_table_injector
            .handle_event(context, event.clone())
        {
            log::error!("Injecting DHT Messages returned error handling message: {e}");
        }

        if let Err(e) = self.control_interface.handle_event(context, event.clone()) {
            log::error!("Control interface returned error handling message: {e}");
        }

        if let Err(e) = self.northbound.handle_event(context, event.clone()) {
            log::error!("Northbound interface returned error handling event: {e}");
        }

        if let Err(e) = self.handle_api.handle_event(context, event.clone()) {
            log::error!("Handling API request returned error: {e}");
        }

        // Check States as returning an error doesn't show an unrecoverable error
        let states: Vec<&dyn UseCaseState> = vec![
            self.forward_message.state(),
            self.failure_handling.state(),
            self.on_disc.state(),
            self.vicinity_disc.state(),
            self.derive_forwarding_tables.state(),
            self.path_probing.state(),
            self.precomputation.state(),
            self.explicit_path_management.state(),
            self.northbound.state(),
        ];
        //// As Injection can be disabled -> Need to append.
        //if let Some(state) = inject_messages.as_ref().map(InjectMessages::state) {
        //    states.push(state);
        //}

        if states.iter().any(|use_case| use_case.is_error()) {
            log::error!("Some use case is in error state");
            Err(UseCaseStateError)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        context::{
            ContextConfig,
            SyncContext,
        },
        domain::{
            ConnectionId,
            InterfaceId,
            Nonce,
            ProtocolMessage,
            ProtocolMessageKind,
            SafeStateSeqNr,
            StateSeqNr,
            UnderlayNeighborUpdate,
            insertion_strategy::UNSStrategy,
            path::{
                InOrderCycleRemover,
                ShortestFirstPathSimplifier,
            },
            protocol_message::{
                CommonHeader,
                RTableData,
                ULNReqRspMessage,
            },
            routing_table::SingleBucketRT,
            underlay_neighbor_table::InMemoryULNTable,
            vicinity::vicinity_graph::PetVicinityGraph,
        },
        runtime::testing::TestingUseCaseRuntime,
        use_cases::UseCaseEvent,
    };

    const BUCKET_SIZE: usize = 20;
    type RT = SingleBucketRT<BUCKET_SIZE>;
    type Ctx = SyncContext<
        RT,
        TestingUseCaseRuntime,
        UNSStrategy<RT, InOrderCycleRemover, ShortestFirstPathSimplifier, BUCKET_SIZE>,
        InMemoryULNTable,
        PetVicinityGraph,
    >;

    fn root() -> NodeId {
        NodeId::with_msb(1)
    }
    fn neighbor() -> NodeId {
        NodeId::with_msb(2)
    }
    fn ulnid() -> UnderlayNeighborId {
        UnderlayNeighborId {
            interface_id: InterfaceId::try_from(1).unwrap(),
            connection_id: ConnectionId(0),
        }
    }

    fn started_pipeline() -> (R2KadPipeline<Ctx, BUCKET_SIZE>, Ctx) {
        crate::tests::init();
        let ctx = Ctx::new(ContextConfig {
            root_id: root(),
            routing_table: RT::new(root()),
            runtime: TestingUseCaseRuntime::with_unique_timer_ids(),
            insertion_strategy: UNSStrategy::new(InOrderCycleRemover, ShortestFirstPathSimplifier),
            uln_table: InMemoryULNTable::new(),
            vicinity_graph: PetVicinityGraph::new(root()),
        });
        let mut pipeline = R2KadPipeline::default();
        pipeline.startup(&ctx).unwrap();
        (pipeline, ctx)
    }

    fn interface(pipeline: &mut R2KadPipeline<Ctx, BUCKET_SIZE>, ctx: &Ctx, up: bool) {
        let interface = ulnid().interface_id;
        let update = if up {
            UnderlayNeighborUpdate::InterfaceUp(interface)
        } else {
            UnderlayNeighborUpdate::InterfaceDown(interface)
        };
        pipeline
            .process_event(ctx, UseCaseEvent::UnderlayUpdate(update))
            .unwrap();
    }

    /// ULNDiscReq of [neighbor], which isn't known yet, received on the interface of [ulnid].
    fn receive_uln_disc_req(pipeline: &mut R2KadPipeline<Ctx, BUCKET_SIZE>, ctx: &Ctx) {
        let request = ProtocolMessage::ULNDiscReq(ULNReqRspMessage {
            common_header: CommonHeader::new(
                ProtocolMessageKind::ULNDiscReq,
                neighbor(),
                root(),
                Some(Nonce::random()),
                StateSeqNr::Value(SafeStateSeqNr::try_from(1).unwrap()),
                0,
            ),
            data: RTableData { contacts: vec![] },
        });
        pipeline
            .process_event(
                ctx,
                UseCaseEvent::Message(request, UnderlayNeighborSource::UnderlayNeighbor(ulnid())),
            )
            .unwrap();
    }

    #[test]
    fn uln_disc_req_on_up_interface_adds_neighbor() {
        let _clock = crate::tests::TestClock::new();
        let (mut pipeline, ctx) = started_pipeline();
        interface(&mut pipeline, &ctx, true);

        receive_uln_disc_req(&mut pipeline, &ctx);

        assert!(ctx.uln_table().contains(&neighbor()));
        assert!(ctx.routing_table().contact(&neighbor()).is_some());
    }

    #[test]
    fn message_on_down_interface_is_dismissed() {
        let _clock = crate::tests::TestClock::new();
        let (mut pipeline, ctx) = started_pipeline();
        interface(&mut pipeline, &ctx, true);
        interface(&mut pipeline, &ctx, false);
        // discard the hellos sent when the interface went up
        let _ = ctx.runtime().output().count();

        // the neighbor sent the request before the interface went down
        receive_uln_disc_req(&mut pipeline, &ctx);

        assert!(!ctx.uln_table().contains(&neighbor()));
        assert!(ctx.routing_table().contact(&neighbor()).is_none());
        assert_eq!(ctx.runtime().output().count(), 0, "no response sent");
    }
}
