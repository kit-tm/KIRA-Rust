//! Serves the requests of the local [control interface](crate::domain::control).

use std::{
    collections::{
        HashMap,
        HashSet,
    },
    marker::PhantomData,
    ops::Deref,
};

use tokio::sync::mpsc::UnboundedSender;

use crate::{
    domain::{
        Contact,
        NodeId,
        RoutingTable,
        ULNState,
        ULNTable,
        UnderlayNeighborId,
        VicinityGraph,
        control::{
            BucketView,
            ContactView,
            ControlEvent,
            RoutingTableView,
            UnderlayNeighborStateView,
            UnderlayNeighborTableView,
            UnderlayNeighborView,
            VicinityGraphView,
            VicinityNodeView,
        },
        key_routing::bucket_subnet,
    },
    use_cases::{
        ApiEvent,
        ContactEvent,
        EventHandler,
        NeverError,
        ReactiveUseCaseState,
        UseCase,
        UseCaseContext,
        UseCaseEvent,
        VicinityEvent,
    },
};

/// Use case answering the requests of the control interface, except for key routes
/// (see [KeyRoutingEntries](super::derive_key_routing_entries::KeyRoutingEntries)),
/// and notifying subscribers about changes of the routing state.
#[derive(Debug)]
pub struct ControlInterface<C, const BUCKET_SIZE: usize> {
    state: ReactiveUseCaseState,
    subscribers: Vec<UnboundedSender<ControlEvent>>,
    _pd: PhantomData<C>,
}

impl<C, const BUCKET_SIZE: usize> Default for ControlInterface<C, BUCKET_SIZE> {
    fn default() -> Self {
        Self {
            state: ReactiveUseCaseState::default(),
            subscribers: Vec::new(),
            _pd: PhantomData,
        }
    }
}

fn contact_view(contact: &Contact) -> ContactView {
    ContactView {
        id: *contact.id(),
        valid: contact.is_valid(),
        uln: contact.is_uln(),
        path: contact
            .path()
            .map(|path| path.into_iter().copied().collect())
            .unwrap_or_default(),
    }
}

/// Builds the [UnderlayNeighborTableView] of the underlay neighbor table.
pub fn underlay_neighbor_table_view<T>(table: &T) -> UnderlayNeighborTableView
where
    T: ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
{
    let mut neighbors: Vec<_> = table
        .iter()
        .map(|(id, (ulnid, state))| UnderlayNeighborView {
            id: *id,
            interface_id: ulnid.interface_id.into(),
            connection_id: ulnid.connection_id.0,
            state: match state {
                ULNState::Tentative => UnderlayNeighborStateView::Tentative,
                ULNState::Bidirectional => UnderlayNeighborStateView::Bidirectional,
            },
        })
        .collect();
    neighbors.sort_by_key(|neighbor| neighbor.id);
    UnderlayNeighborTableView {
        state_seq_nr: (*table.state_seq_nr()).into(),
        neighbors,
    }
}

/// Builds the [VicinityGraphView] of the vicinity graph of the node `root`.
pub fn vicinity_graph_view(root: NodeId, graph: &impl VicinityGraph) -> VicinityGraphView {
    let mut nodes: Vec<_> = std::iter::once(root)
        .chain(graph.nodes().filter(|node| *node != root))
        .map(|id| {
            let entry = graph.entry(&id);
            let mut neighbors: Vec<_> = graph.vicinity(&id).collect();
            neighbors.sort();
            VicinityNodeView {
                id,
                distance: if id == root {
                    Some(0)
                } else {
                    graph.root_distance(&id)
                },
                observed_ssn: entry.map(|entry| (*entry.observed_ssn()).into()),
                synced_ssn: entry.and_then(|entry| entry.synced_ssn().map(|ssn| (*ssn).into())),
                neighbors,
            }
        })
        .collect();
    nodes.sort_by_key(|node| node.id);
    VicinityGraphView { root, nodes }
}

/// Builds the [RoutingTableView] of the routing table.
pub fn routing_table_view<'a, RT, const BUCKET_SIZE: usize>(
    root: NodeId,
    routing_table: &'a RT,
) -> RoutingTableView
where
    RT: RoutingTable<'a, BUCKET_SIZE>,
{
    let last = routing_table.get_bucket_index(&root);
    // the ranges of buckets are only derived for an acceleration factor of one
    let single_bit_levels = routing_table.get_bucket_prefix_length(0) == 1;
    let mut in_buckets = HashSet::new();
    let buckets = routing_table
        .bucket_iter()
        .enumerate()
        .map(|(index, bucket)| {
            let contacts: Vec<_> = bucket
                .iter()
                .inspect(|contact| {
                    in_buckets.insert(*contact.id());
                })
                .map(contact_view)
                .collect();
            let ranges = if single_bit_levels {
                vec![bucket_subnet(&root, index as u8, last as u8).into()]
            } else {
                vec![]
            };
            BucketView {
                index,
                ranges,
                full: bucket.is_full(),
                contacts,
            }
        })
        .collect();
    let protected = routing_table
        .iter()
        .filter(|contact| !in_buckets.contains(contact.id()))
        .map(contact_view)
        .collect();

    RoutingTableView {
        root,
        bucket_size: BUCKET_SIZE,
        buckets,
        protected,
    }
}

impl<C, const BUCKET_SIZE: usize> ControlInterface<C, BUCKET_SIZE> {
    fn notify(&mut self, events: impl IntoIterator<Item = ControlEvent>) {
        for event in events {
            self.subscribers
                .retain(|subscriber| subscriber.send(event.clone()).is_ok());
        }
    }
}

impl<C, const BUCKET_SIZE: usize> EventHandler for ControlInterface<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
{
    type Context = C;
    type Error = NeverError;
    type Value = ();

    fn handle_event(&mut self, context: &C, event: UseCaseEvent) -> Result<(), NeverError> {
        match event {
            UseCaseEvent::API(ApiEvent::RoutingTableView(sender)) => {
                let view = routing_table_view::<_, BUCKET_SIZE>(
                    *context.root_id(),
                    &*context.routing_table(),
                );
                // the requester may have given up waiting
                let _ = sender.send(view);
            }
            UseCaseEvent::API(ApiEvent::UnderlayNeighbors(sender)) => {
                let mut neighbors: Vec<_> = context
                    .uln_table()
                    .iter()
                    .filter(|(_, (_, state))| matches!(state, ULNState::Bidirectional))
                    .map(|(id, _)| *id)
                    .collect();
                neighbors.sort();
                let _ = sender.send((neighbors, *context.uln_table().state_seq_nr()));
            }
            UseCaseEvent::API(ApiEvent::Subscribe(sender)) => self.subscribers.push(sender),
            UseCaseEvent::Contact(event) if !self.subscribers.is_empty() => {
                let events = match *event {
                    ContactEvent::New(contact) => {
                        vec![ControlEvent::ContactAdded { id: *contact.id() }]
                    }
                    ContactEvent::Removed(contact) => {
                        vec![ControlEvent::ContactRemoved { id: *contact.id() }]
                    }
                    ContactEvent::Updated { new, old } if new.id() != old.id() => vec![
                        ControlEvent::ContactRemoved { id: *old.id() },
                        ControlEvent::ContactAdded { id: *new.id() },
                    ],
                    ContactEvent::Updated { new, .. } => {
                        vec![ControlEvent::ContactUpdated { id: *new.id() }]
                    }
                    ContactEvent::BucketUpdated(_) | ContactEvent::NewBucket(_) => {
                        vec![ControlEvent::BucketsChanged]
                    }
                    ContactEvent::Proposed(_) => vec![],
                };
                self.notify(events);
            }
            UseCaseEvent::UnderlayUpdate(_) | UseCaseEvent::Vicinity(VicinityEvent::SSNChanged)
                if !self.subscribers.is_empty() =>
            {
                self.notify([ControlEvent::UnderlayChanged]);
            }
            _ => {}
        }
        Ok(())
    }
}

impl<C, const BUCKET_SIZE: usize> UseCase for ControlInterface<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
{
    type State = ReactiveUseCaseState;

    fn start(&mut self, _context: &C) -> Result<(), NeverError> {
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
        context::{
            ContextConfig,
            SyncContext,
        },
        domain::{
            ConnectionId,
            InterfaceId,
            KeySubnet,
            Path,
            SafeStateSeqNr,
            ULNTable,
            insertion_strategy::UNSStrategy,
            path::{
                InOrderCycleRemover,
                ShortestFirstPathSimplifier,
            },
            routing_table::{
                FlatRoutingTable,
                ProtectedRoutingTable,
            },
            underlay_neighbor_table::InMemoryULNTable,
            vicinity::vicinity_graph::PetVicinityGraph,
        },
        runtime::testing::TestingUseCaseRuntime,
    };

    const BUCKET_SIZE: usize = 2;
    type RT = ProtectedRoutingTable<BUCKET_SIZE, 1>;
    type Ctx = SyncContext<
        RT,
        TestingUseCaseRuntime,
        UNSStrategy<RT, InOrderCycleRemover, ShortestFirstPathSimplifier, BUCKET_SIZE>,
        InMemoryULNTable,
        PetVicinityGraph,
    >;

    fn id(bits: &str) -> NodeId {
        let value = u128::from_str_radix(bits, 2).unwrap();
        NodeId::from(value << (NodeId::BITS as usize - bits.len()))
    }

    fn context(root: NodeId) -> Ctx {
        crate::tests::init();
        Ctx::new(ContextConfig {
            root_id: root,
            routing_table: ProtectedRoutingTable::from(FlatRoutingTable::new(root).unwrap()),
            runtime: TestingUseCaseRuntime::default(),
            insertion_strategy: UNSStrategy::new(InOrderCycleRemover, ShortestFirstPathSimplifier),
            uln_table: InMemoryULNTable::new(),
            vicinity_graph: PetVicinityGraph::new(root),
        })
    }

    fn contact(path: &[NodeId]) -> Contact {
        Contact::new(
            Path::try_from(path).unwrap(),
            SafeStateSeqNr::try_from(1).unwrap(),
        )
    }

    #[test]
    fn routing_table_view_has_bucket_ranges_and_paths() {
        let _clock = crate::tests::TestClock::new();
        let root = id("0000");
        let ctx = context(root);
        let (far, near1, near2, near3) = (id("1"), id("0001"), id("0010"), id("0011"));
        {
            let mut rt = ctx.routing_table_mut();
            rt.insert(contact(&[far])).unwrap();
            rt.insert(contact(&[far, near1])).unwrap();
            rt.insert(contact(&[far, near2])).unwrap();
            // splits the last bucket
            rt.insert(contact(&[far, near3])).unwrap();
        }

        let view = routing_table_view::<_, BUCKET_SIZE>(root, &*ctx.routing_table());

        assert_eq!(view.root, root);
        assert_eq!(view.bucket_size, BUCKET_SIZE);
        let last = view.buckets.len() - 1;
        for bucket in &view.buckets {
            let subnet = KeySubnet::from(bucket.ranges[0]);
            for contact in &bucket.contacts {
                assert!(subnet.contains(&contact.id), "{} in {subnet}", contact.id);
                assert_eq!(contact.path.last(), Some(&contact.id));
            }
            if bucket.index == last {
                assert!(subnet.contains(&root));
            } else {
                assert_eq!(subnet.length() as usize, bucket.index + 1);
                assert!(!subnet.contains(&root));
            }
        }
        // a contact with a direct path is an underlay neighbor, kept besides the buckets
        let far_view = view
            .protected
            .iter()
            .find(|contact| contact.id == far)
            .expect("underlay neighbor is protected");
        assert_eq!(far_view.path, vec![far]);
        assert!(far_view.valid && far_view.uln);
        let total: usize = view.buckets.iter().map(|b| b.contacts.len()).sum();
        assert_eq!(total + view.protected.len(), 4);
    }

    #[test]
    fn subscribers_are_notified_until_they_disconnect() {
        let _clock = crate::tests::TestClock::new();
        let root = id("0000");
        let ctx = context(root);
        let mut use_case = ControlInterface::<Ctx, BUCKET_SIZE>::default();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        use_case
            .handle_event(&ctx, UseCaseEvent::API(ApiEvent::Subscribe(sender)))
            .unwrap();

        let added = contact(&[id("1")]);
        use_case
            .handle_event(
                &ctx,
                UseCaseEvent::Contact(Box::new(ContactEvent::New(added.clone()))),
            )
            .unwrap();
        use_case
            .handle_event(&ctx, UseCaseEvent::Vicinity(VicinityEvent::SSNChanged))
            .unwrap();
        assert_eq!(
            receiver.try_recv(),
            Ok(ControlEvent::ContactAdded { id: id("1") })
        );
        assert_eq!(receiver.try_recv(), Ok(ControlEvent::UnderlayChanged));

        drop(receiver);
        use_case
            .handle_event(
                &ctx,
                UseCaseEvent::Contact(Box::new(ContactEvent::Removed(added))),
            )
            .unwrap();
        assert!(use_case.subscribers.is_empty());
    }

    #[test]
    fn underlay_neighbors_are_the_bidirectional_ones() {
        let _clock = crate::tests::TestClock::new();
        let ctx = context(id("0000"));
        let ulnid = UnderlayNeighborId {
            interface_id: InterfaceId::try_from(1).unwrap(),
            connection_id: ConnectionId(0),
        };
        {
            let mut uln_table = ctx.uln_table_mut();
            uln_table.insert(id("1"), ulnid);
            uln_table.confirm(id("1"), ulnid);
            uln_table.insert(id("01"), ulnid);
        }
        let mut use_case = ControlInterface::<Ctx, BUCKET_SIZE>::default();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        use_case
            .handle_event(&ctx, UseCaseEvent::API(ApiEvent::UnderlayNeighbors(sender)))
            .unwrap();
        let (neighbors, ssn) = receiver.try_recv().unwrap();
        assert_eq!(neighbors, vec![id("1")]);
        assert_eq!(&ssn, ctx.uln_table().state_seq_nr());
    }
}
