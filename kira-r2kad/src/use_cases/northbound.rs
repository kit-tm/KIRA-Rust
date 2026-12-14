//! Northbound interface of R²/KAD for overlay applications such as the
//! distributed hash table (DHT) module.
//!
//! Similar to the northbound interface of an SDN controller, it exposes the
//! routing state and routing decisions of R²/KAD to the layer above, without
//! letting applications modify them.

use std::{
    collections::HashMap,
    convert::Infallible,
    fmt::Debug,
    marker::PhantomData,
    ops::Deref,
};

use tokio::sync::mpsc::{
    UnboundedSender,
    error::SendError,
};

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
            KeyRouteView,
            RoutingTableView,
            UnderlayNeighborTableView,
            VicinityGraphView,
        },
    },
    use_cases::{
        ContactEvent,
        EventHandler,
        ReactiveUseCaseState,
        UseCase,
        UseCaseContext,
        UseCaseEvent,
        VicinityEvent,
    },
};

/// Callback channel used to answer a [NorthboundRequest].
///
/// An unbounded [mpsc](tokio::sync::mpsc) channel is used (instead of a oneshot channel)
/// since [UseCaseEvent]s have to be [Clone].
pub type Responder<T> = UnboundedSender<T>;

/// An overlay contact as seen by an overlay application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayContact {
    /// [NodeId] of the contact.
    pub id: NodeId,
    /// Whether the contact is currently valid (reachable).
    pub valid: bool,
    /// Overlay path from this node to the contact.
    ///
    /// Starts with an underlay neighbor and ends with the contact.
    /// Empty if no path is known.
    pub path: Vec<NodeId>,
}

impl From<&Contact> for OverlayContact {
    fn from(contact: &Contact) -> Self {
        Self {
            id: *contact.id(),
            valid: contact.is_valid(),
            path: contact
                .path()
                .map(|path| path.into_iter().copied().collect())
                .unwrap_or_default(),
        }
    }
}

/// Result of a [next hop](NorthboundRequest::NextHop) query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextHop {
    /// This node is closest to the key and therefore the root.
    Local,
    /// The next overlay hop towards the key.
    Contact(OverlayContact),
}

/// Contact notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayContactEvent {
    /// A contact became valid, or a valid contact was added.
    Valid(OverlayContact),
    /// A contact became invalid.
    Invalid(OverlayContact),
    /// A contact was removed from the routing table.
    Removed(OverlayContact),
    /// A contact (`old`) was replaced by another one (`new`).
    Replaced {
        /// The contact that was removed.
        old: OverlayContact,
        /// The contact that took its place.
        new: OverlayContact,
    },
}

impl OverlayContactEvent {
    /// Derives the [OverlayContactEvent] from a routing table [ContactEvent].
    ///
    /// Returns [None] for events not relevant to overlay applications,
    /// e.g. path changes of a contact that remains valid.
    pub fn from_contact_event(event: &ContactEvent) -> Option<Self> {
        match event {
            ContactEvent::New(contact) if contact.is_valid() => Some(Self::Valid(contact.into())),
            ContactEvent::Removed(contact) => Some(Self::Removed(contact.into())),
            ContactEvent::Updated { new, old } if new.id() != old.id() => Some(Self::Replaced {
                old: old.as_ref().into(),
                new: new.as_ref().into(),
            }),
            ContactEvent::Updated { new, old } => match (old.is_valid(), new.is_valid()) {
                (false, true) => Some(Self::Valid(new.as_ref().into())),
                (true, false) => Some(Self::Invalid(new.as_ref().into())),
                _ => None,
            },
            ContactEvent::New(_) // not using `_ => None` as new ContactEvents may be interesting
            | ContactEvent::Proposed(_)
            | ContactEvent::BucketUpdated(_)
            | ContactEvent::NewBucket(_) => None,
        }
    }
}

/// What a subscriber of [MonitorRoutingTable](NorthboundRequest::MonitorRoutingTable) is
/// notified about.
///
/// Overlay applications like the DHT only need [contacts](Self::contacts): they don't have to
/// reason about buckets or the underlay.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MonitorSelection {
    /// Contacts becoming valid or invalid, added, removed or replaced
    /// ([MonitorEvent::Contact]).
    pub contacts: bool,
    /// Changes of the buckets: their contacts (including the paths) and their ranges
    /// ([MonitorEvent::Bucket]).
    pub buckets: bool,
    /// Changes of the underlay neighbors ([MonitorEvent::UnderlayNeighborTable]).
    pub underlay: bool,
}

impl MonitorSelection {
    /// All notifications.
    pub const ALL: Self = Self {
        contacts: true,
        buckets: true,
        underlay: true,
    };
    /// Only the [contacts](Self::contacts).
    pub const CONTACTS: Self = Self {
        contacts: true,
        buckets: false,
        underlay: false,
    };
}

/// A notification of [MonitorRoutingTable](NorthboundRequest::MonitorRoutingTable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorEvent {
    /// A contact changed ([MonitorSelection::contacts]).
    ///
    /// Initially a [Valid](OverlayContactEvent::Valid) event for every valid contact,
    /// unless [MonitorSelection::buckets] is selected.
    Contact(OverlayContactEvent),
    /// The routing table with its buckets: the initial state if [MonitorSelection::buckets]
    /// is selected.
    RoutingTable(RoutingTableView),
    /// The bucket with this index changed: a contact in its range was added, removed or
    /// updated (e.g. its path), or its range changed as a bucket was split
    /// ([MonitorSelection::buckets]).
    Bucket(usize),
    /// The underlay neighbor table: initially and after it changed
    /// ([MonitorSelection::underlay]).
    UnderlayNeighborTable(UnderlayNeighborTableView),
}

/// Requests of overlay applications to KIRA.
#[derive(Debug, Clone)]
pub enum NorthboundRequest {
    /// The [NodeId] of this node.
    NodeId(Responder<NodeId>),
    /// Up to `n` valid contacts strictly ordered by XOR distance to `key`.
    ///
    /// This node itself is never part of the result.
    Closest {
        key: NodeId,
        n: usize,
        responder: Responder<Vec<OverlayContact>>,
    },
    /// The next overlay hop towards `key` as chosen by R²/KAD's routing.
    NextHop {
        key: NodeId,
        responder: Responder<NextHop>,
    },
    /// The contact with the given [NodeId] if it is known.
    Contact {
        id: NodeId,
        responder: Responder<Option<OverlayContact>>,
    },
    /// Subscribe to the changes of the routing state given by `selection`.
    ///
    /// If `initial` is set, the current state is sent first (see [MonitorEvent]).
    /// The subscription ends as soon as the receiver is dropped.
    MonitorRoutingTable {
        initial: bool,
        selection: MonitorSelection,
        subscriber: UnboundedSender<MonitorEvent>,
    },
    /// The routing table of this node with its buckets, e.g. for diagnostics.
    RoutingTable(Responder<RoutingTableView>),
    /// The underlay neighbor table of this node, e.g. for diagnostics.
    UnderlayNeighborTable(Responder<UnderlayNeighborTableView>),
    /// The vicinity graph of this node, e.g. for diagnostics.
    VicinityGraph(Responder<VicinityGraphView>),
    /// Where the forwarding tier routes packets to the KeyIP of `key` (key-based routing).
    ///
    /// Answered by [DeriveFwdTableEntries](super::derive_fwd_table_entries::DeriveFwdTableEntries),
    /// which derives the key routes.
    KeyRoute {
        key: NodeId,
        responder: Responder<KeyRouteView>,
    },
}

impl PartialEq for NorthboundRequest {
    fn eq(&self, other: &Self) -> bool {
        use NorthboundRequest::*;
        match (self, other) {
            (NodeId(a), NodeId(b)) => a.same_channel(b),
            (RoutingTable(a), RoutingTable(b)) => a.same_channel(b),
            (UnderlayNeighborTable(a), UnderlayNeighborTable(b)) => a.same_channel(b),
            (VicinityGraph(a), VicinityGraph(b)) => a.same_channel(b),
            (
                KeyRoute {
                    key: ka,
                    responder: a,
                },
                KeyRoute {
                    key: kb,
                    responder: b,
                },
            ) => ka == kb && a.same_channel(b),
            (
                Closest {
                    key: ka,
                    n: na,
                    responder: a,
                },
                Closest {
                    key: kb,
                    n: nb,
                    responder: b,
                },
            ) => ka == kb && na == nb && a.same_channel(b),
            (
                NextHop {
                    key: ka,
                    responder: a,
                },
                NextHop {
                    key: kb,
                    responder: b,
                },
            ) => ka == kb && a.same_channel(b),
            (
                Contact {
                    id: ia,
                    responder: a,
                },
                Contact {
                    id: ib,
                    responder: b,
                },
            ) => ia == ib && a.same_channel(b),
            (
                MonitorRoutingTable {
                    initial: ia,
                    selection: sa,
                    subscriber: a,
                },
                MonitorRoutingTable {
                    initial: ib,
                    selection: sb,
                    subscriber: b,
                },
            ) => ia == ib && sa == sb && a.same_channel(b),
            _ => false,
        }
    }
}

/// Use case serving the [northbound interface](self) to overlay applications.
#[derive(Debug)]
pub struct NorthboundInterface<C, const BUCKET_SIZE: usize> {
    _c: PhantomData<C>,
    state: ReactiveUseCaseState,
    subscribers: Vec<Subscriber>,
    /// The underlay neighbor table last sent to the subscribers.
    underlay: Option<UnderlayNeighborTableView>,
}

/// A subscriber of [MonitorRoutingTable](NorthboundRequest::MonitorRoutingTable).
#[derive(Debug)]
struct Subscriber {
    selection: MonitorSelection,
    sender: UnboundedSender<MonitorEvent>,
}

impl<C, const BUCKET_SIZE: usize> NorthboundInterface<C, BUCKET_SIZE> {
    /// Number of active subscriptions to the routing state.
    pub fn subscribers(&self) -> usize {
        self.subscribers.len()
    }

    /// Sends the event built by `event` to the subscribers that selected it, and drops the
    /// subscribers that are gone.
    fn notify(
        &mut self,
        selected: impl Fn(&MonitorSelection) -> bool,
        event: impl FnOnce() -> MonitorEvent,
    ) {
        if !self.subscribers.iter().any(|s| selected(&s.selection)) {
            return;
        }
        let event = event();
        log::trace!(target: "northbound", "Notify subscribers: {event:?}");
        self.subscribers.retain(|subscriber| {
            !selected(&subscriber.selection) || subscriber.sender.send(event.clone()).is_ok()
        });
    }
}

impl<C, const BUCKET_SIZE: usize> Default for NorthboundInterface<C, BUCKET_SIZE> {
    fn default() -> Self {
        Self {
            _c: PhantomData,
            state: ReactiveUseCaseState::default(),
            subscribers: Vec::new(),
            underlay: None,
        }
    }
}

impl<C, const BUCKET_SIZE: usize> NorthboundInterface<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    C::VicinityGraph: VicinityGraph,
{
    /// Valid contacts strictly ordered by XOR distance to `key`.
    fn closest(&self, context: &C, key: &NodeId, n: usize) -> Vec<OverlayContact> {
        let routing_table = context.routing_table();

        // `n` is chosen by the overlay application:
        // never return (or allocate for) more contacts than there are,
        // as the routing table preallocates `n` entries.
        let n = n.min(routing_table.len());
        routing_table
            .closest(key, n)
            .into_iter()
            .map(|(_, c)| OverlayContact::from(&c))
            .collect()
    }

    fn next_hop(&self, context: &C, key: &NodeId) -> NextHop {
        match context.routing_table().next_hop(key) {
            Some(contact) => NextHop::Contact((&contact).into()),
            None => NextHop::Local,
        }
    }

    fn handle_request(&mut self, context: &C, request: NorthboundRequest) {
        // A failing responder means the requester is gone; nothing to do then.
        match request {
            NorthboundRequest::NodeId(responder) => {
                let _ = responder.send(*context.root_id());
            }
            NorthboundRequest::Closest { key, n, responder } => {
                let _ = responder.send(self.closest(context, &key, n));
            }
            NorthboundRequest::NextHop { key, responder } => {
                let _ = responder.send(self.next_hop(context, &key));
            }
            NorthboundRequest::Contact { id, responder } => {
                let contact = context
                    .routing_table()
                    .contact(&id)
                    .map(OverlayContact::from);
                let _ = responder.send(contact);
            }
            NorthboundRequest::MonitorRoutingTable {
                initial,
                selection,
                subscriber,
            } => {
                if initial && self.initial(context, selection, &subscriber).is_err() {
                    return;
                }
                self.subscribers.push(Subscriber {
                    selection,
                    sender: subscriber,
                });
            }
            NorthboundRequest::RoutingTable(responder) => {
                let view = super::control_interface::routing_table_view::<_, BUCKET_SIZE>(
                    *context.root_id(),
                    &*context.routing_table(),
                );
                let _ = responder.send(view);
            }
            NorthboundRequest::UnderlayNeighborTable(responder) => {
                let view =
                    super::control_interface::underlay_neighbor_table_view(&*context.uln_table());
                let _ = responder.send(view);
            }
            NorthboundRequest::VicinityGraph(responder) => {
                let view = super::control_interface::vicinity_graph_view(
                    *context.root_id(),
                    &*context.vicinity_graph(),
                );
                let _ = responder.send(view);
            }
            // answered by DeriveFwdTableEntries
            NorthboundRequest::KeyRoute { .. } => {}
        }
    }

    /// Sends the current state selected by `selection` to a new subscriber.
    ///
    /// Without [buckets](MonitorSelection::buckets), the routing table is a flat list of the
    /// valid contacts, so that applications don't have to reason about buckets.
    fn initial(
        &mut self,
        context: &C,
        selection: MonitorSelection,
        subscriber: &UnboundedSender<MonitorEvent>,
    ) -> Result<(), SendError<MonitorEvent>> {
        if selection.buckets {
            let view = super::control_interface::routing_table_view::<_, BUCKET_SIZE>(
                *context.root_id(),
                &*context.routing_table(),
            );
            subscriber.send(MonitorEvent::RoutingTable(view))?;
        } else if selection.contacts {
            let routing_table = context.routing_table();
            let snapshot = routing_table
                .iter()
                .filter(|contact| contact.is_valid())
                .map(|contact| MonitorEvent::Contact(OverlayContactEvent::Valid(contact.into())));
            for event in snapshot {
                subscriber.send(event)?;
            }
        }
        if selection.underlay {
            let view = self.underlay_view(context);
            // later changes are compared with the table the subscribers know
            if !self.subscribers.iter().any(|s| s.selection.underlay) {
                self.underlay = Some(view.clone());
            }
            subscriber.send(MonitorEvent::UnderlayNeighborTable(view))?;
        }
        Ok(())
    }

    fn underlay_view(&self, context: &C) -> UnderlayNeighborTableView {
        super::control_interface::underlay_neighbor_table_view(&*context.uln_table())
    }

    /// Notifies the subscribers about a change of the routing table.
    fn contact_changed(&mut self, context: &C, event: &ContactEvent) {
        if let Some(event) = OverlayContactEvent::from_contact_event(event) {
            self.notify(|s| s.contacts, || MonitorEvent::Contact(event));
        }
        if !self.subscribers.iter().any(|s| s.selection.buckets) {
            return;
        }
        let bucket = |id: &NodeId| context.routing_table().get_bucket_index(id);
        let buckets = match event {
            ContactEvent::New(contact) | ContactEvent::Removed(contact) => {
                vec![bucket(contact.id())]
            }
            ContactEvent::Updated { new, old } => {
                let (new, old) = (bucket(new.id()), bucket(old.id()));
                if new == old {
                    vec![new]
                } else {
                    vec![old, new]
                }
            }
            ContactEvent::BucketUpdated(index) | ContactEvent::NewBucket(index) => vec![*index],
            // not inserted
            ContactEvent::Proposed(_) => vec![],
        };
        for index in buckets {
            self.notify(|s| s.buckets, || MonitorEvent::Bucket(index));
        }
    }

    /// Notifies the subscribers if the underlay neighbor table changed.
    fn underlay_changed(&mut self, context: &C) {
        if !self.subscribers.iter().any(|s| s.selection.underlay) {
            return;
        }
        let view = self.underlay_view(context);
        if self.underlay.as_ref() == Some(&view) {
            return;
        }
        self.underlay = Some(view.clone());
        self.notify(|s| s.underlay, || MonitorEvent::UnderlayNeighborTable(view));
    }
}

impl<C, const BUCKET_SIZE: usize> EventHandler for NorthboundInterface<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    C::VicinityGraph: VicinityGraph,
{
    type Context = C;
    type Error = Infallible;
    type Value = ();

    #[tracing::instrument(target = "northbound", name = "northbound", skip_all)]
    fn handle_event(&mut self, context: &C, event: UseCaseEvent) -> Result<(), Self::Error> {
        match event {
            UseCaseEvent::Northbound(request) => self.handle_request(context, request),
            UseCaseEvent::Contact(event) => self.contact_changed(context, &event),
            // tentative underlay neighbors are added on messages, the others change the
            // state sequence number
            UseCaseEvent::UnderlayUpdate(_)
            | UseCaseEvent::Message(..)
            | UseCaseEvent::Vicinity(VicinityEvent::SSNChanged) => self.underlay_changed(context),
            _ => {}
        }
        Ok(())
    }
}

impl<C, const BUCKET_SIZE: usize> UseCase for NorthboundInterface<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    C::VicinityGraph: VicinityGraph,
{
    type State = ReactiveUseCaseState;

    fn start(&mut self, _context: &C) -> Result<(), Self::Error> {
        Ok(())
    }

    fn state(&self) -> &Self::State {
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;
    use crate::{
        context::{
            ContextConfig,
            SyncContext,
        },
        domain::{
            NotViaStateList,
            Path,
            SafeStateSeqNr,
            control::{
                UnderlayNeighborStateView,
                UnderlayNeighborView,
                VicinityNodeView,
            },
            routing_table::SingleBucketRT,
            underlay_neighbor_table::InMemoryULNTable,
            vicinity::vicinity_graph::PetVicinityGraph,
        },
        runtime::testing::TestingUseCaseRuntime,
    };

    type TestContext = SyncContext<
        SingleBucketRT<20>,
        TestingUseCaseRuntime,
        (),
        InMemoryULNTable,
        PetVicinityGraph,
    >;

    const ROOT: u8 = 0x10;

    fn contact(path: &[u8]) -> Contact {
        let path = Path::try_from(
            path.iter()
                .map(|lsb| NodeId::with_lsb(*lsb))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        Contact::new(path, SafeStateSeqNr::try_from(1).unwrap())
    }

    fn context(contacts: impl IntoIterator<Item = Contact>) -> TestContext {
        let root_id = NodeId::with_lsb(ROOT);
        let mut routing_table = SingleBucketRT::<20>::new(root_id);
        for contact in contacts {
            routing_table.insert(contact).unwrap();
        }
        SyncContext::new(ContextConfig {
            root_id,
            routing_table,
            uln_table: InMemoryULNTable::new(),
            insertion_strategy: (),
            runtime: TestingUseCaseRuntime::default(),
            vicinity_graph: PetVicinityGraph::new(root_id),
        })
    }

    fn request<T>(
        use_case: &mut NorthboundInterface<TestContext, 20>,
        context: &TestContext,
        build: impl FnOnce(Responder<T>) -> NorthboundRequest,
    ) -> T {
        let (tx, mut rx) = unbounded_channel();
        use_case
            .handle_event(context, UseCaseEvent::Northbound(build(tx)))
            .unwrap();
        rx.try_recv().expect("request should be answered")
    }

    #[test]
    fn node_id() {
        let _clock = crate::tests::TestClock::new();
        let context = context([]);
        let mut use_case = NorthboundInterface::default();
        let id = request(&mut use_case, &context, NorthboundRequest::NodeId);
        assert_eq!(id, NodeId::with_lsb(ROOT));
    }

    #[test]
    fn closest_is_strictly_xor_ordered_and_valid_only() {
        let _clock = crate::tests::TestClock::new();
        let mut invalid = contact(&[0x01, 0x03]);
        invalid.set_invalid(NotViaStateList::default());
        let context = context([
            contact(&[0x01]),
            contact(&[0x02]),
            invalid,
            contact(&[0x01, 0x0f]),
            contact(&[0x01, 0x08]),
        ]);
        let mut use_case = NorthboundInterface::default();

        let key = NodeId::with_lsb(0x07);
        let closest = request(&mut use_case, &context, |responder| {
            NorthboundRequest::Closest {
                key,
                n: 3,
                responder,
            }
        });
        let ids: Vec<_> = closest.iter().map(|c| c.id).collect();
        // XOR distances to 0x07: 0x01 -> 6, 0x02 -> 5, 0x08 -> 15, 0x0f -> 8
        assert_eq!(
            ids,
            vec![
                NodeId::with_lsb(0x02),
                NodeId::with_lsb(0x01),
                NodeId::with_lsb(0x0f)
            ]
        );
        assert!(closest.iter().all(|c| c.valid));
        assert_eq!(
            closest[2].path,
            vec![NodeId::with_lsb(0x01), NodeId::with_lsb(0x0f)]
        );
        assert_eq!(closest[0].id, NodeId::with_lsb(0x02));
    }

    #[test]
    fn next_hop() {
        let _clock = crate::tests::TestClock::new();
        let context = context([contact(&[0x01]), contact(&[0x01, 0x30])]);
        let mut use_case = NorthboundInterface::default();

        // root (0x10) is closest to itself
        let local = request(&mut use_case, &context, |responder| {
            NorthboundRequest::NextHop {
                key: NodeId::with_lsb(0x11),
                responder,
            }
        });
        assert_eq!(local, NextHop::Local);

        let remote = request(&mut use_case, &context, |responder| {
            NorthboundRequest::NextHop {
                key: NodeId::with_lsb(0x31),
                responder,
            }
        });
        let NextHop::Contact(remote) = remote else {
            panic!("expected next hop contact, got {remote:?}");
        };
        assert_eq!(remote.id, NodeId::with_lsb(0x30));
    }

    #[test]
    fn contact_lookup() {
        let _clock = crate::tests::TestClock::new();
        let context = context([contact(&[0x01])]);
        let mut use_case = NorthboundInterface::default();

        let known = request(&mut use_case, &context, |responder| {
            NorthboundRequest::Contact {
                id: NodeId::with_lsb(0x01),
                responder,
            }
        });
        assert_eq!(known.map(|c| c.id), Some(NodeId::with_lsb(0x01)));

        let unknown = request(&mut use_case, &context, |responder| {
            NorthboundRequest::Contact {
                id: NodeId::with_lsb(0x02),
                responder,
            }
        });
        assert_eq!(unknown, None);
    }

    #[test]
    fn monitor_contacts() {
        let _clock = crate::tests::TestClock::new();
        let neighbor = contact(&[0x01]);
        let context = context([neighbor.clone()]);
        let mut use_case = NorthboundInterface::default();

        let (tx, mut rx) = unbounded_channel();
        use_case
            .handle_event(
                &context,
                UseCaseEvent::Northbound(NorthboundRequest::MonitorRoutingTable {
                    initial: true,
                    selection: MonitorSelection::CONTACTS,
                    subscriber: tx,
                }),
            )
            .unwrap();
        // initial snapshot
        assert_eq!(
            rx.try_recv().unwrap(),
            MonitorEvent::Contact(OverlayContactEvent::Valid((&neighbor).into()))
        );
        assert!(rx.try_recv().is_err());

        let fire = |use_case: &mut NorthboundInterface<TestContext, 20>, event: ContactEvent| {
            use_case
                .handle_event(&context, UseCaseEvent::Contact(Box::new(event)))
                .unwrap();
        };

        // new valid contact
        let other = contact(&[0x01, 0x02]);
        fire(&mut use_case, ContactEvent::New(other.clone()));
        assert_eq!(
            rx.try_recv().unwrap(),
            MonitorEvent::Contact(OverlayContactEvent::Valid((&other).into()))
        );

        // proposed contacts are not reported
        fire(&mut use_case, ContactEvent::Proposed(other.clone()));
        assert!(rx.try_recv().is_err());

        // valid -> invalid
        let mut invalid = other.clone();
        invalid.set_invalid(NotViaStateList::default());
        fire(
            &mut use_case,
            ContactEvent::Updated {
                new: Box::new(invalid.clone()),
                old: Box::new(other.clone()),
            },
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            MonitorEvent::Contact(OverlayContactEvent::Invalid((&invalid).into()))
        );

        // invalid -> valid
        fire(
            &mut use_case,
            ContactEvent::Updated {
                new: Box::new(other.clone()),
                old: Box::new(invalid.clone()),
            },
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            MonitorEvent::Contact(OverlayContactEvent::Valid((&other).into()))
        );

        // valid -> valid (e.g. path change) is only a change of the buckets
        fire(
            &mut use_case,
            ContactEvent::Updated {
                new: Box::new(other.clone()),
                old: Box::new(other.clone()),
            },
        );
        assert!(rx.try_recv().is_err());

        // replaced
        let replacement = contact(&[0x01, 0x03]);
        fire(
            &mut use_case,
            ContactEvent::Updated {
                new: Box::new(replacement.clone()),
                old: Box::new(other.clone()),
            },
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            MonitorEvent::Contact(OverlayContactEvent::Replaced {
                old: (&other).into(),
                new: (&replacement).into(),
            })
        );

        // removed
        fire(&mut use_case, ContactEvent::Removed(replacement.clone()));
        assert_eq!(
            rx.try_recv().unwrap(),
            MonitorEvent::Contact(OverlayContactEvent::Removed((&replacement).into()))
        );

        // subscription ends with dropped receiver
        drop(rx);
        fire(&mut use_case, ContactEvent::Removed(neighbor));
        assert_eq!(use_case.subscribers(), 0);
    }

    /// Subscribes to the routing state selected by `selection`.
    fn monitor(
        use_case: &mut NorthboundInterface<TestContext, 20>,
        context: &TestContext,
        selection: MonitorSelection,
    ) -> tokio::sync::mpsc::UnboundedReceiver<MonitorEvent> {
        let (subscriber, events) = unbounded_channel();
        let request = NorthboundRequest::MonitorRoutingTable {
            initial: true,
            selection,
            subscriber,
        };
        use_case
            .handle_event(context, UseCaseEvent::Northbound(request))
            .unwrap();
        events
    }

    fn drain(events: &mut tokio::sync::mpsc::UnboundedReceiver<MonitorEvent>) -> Vec<MonitorEvent> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    #[test]
    fn monitor_buckets() {
        let _clock = crate::tests::TestClock::new();
        let neighbor = contact(&[0x01]);
        let context = context([neighbor.clone()]);
        let mut use_case = NorthboundInterface::default();
        let mut contacts = monitor(&mut use_case, &context, MonitorSelection::CONTACTS);
        let mut buckets = monitor(
            &mut use_case,
            &context,
            MonitorSelection {
                buckets: true,
                ..MonitorSelection::default()
            },
        );

        // the routing table with its buckets instead of the flat list of contacts
        let [MonitorEvent::RoutingTable(table)] = &drain(&mut buckets)[..] else {
            panic!("expected the routing table");
        };
        assert_eq!(table.root, NodeId::with_lsb(ROOT));
        assert_eq!(drain(&mut contacts).len(), 1);

        let fire = |use_case: &mut NorthboundInterface<TestContext, 20>, event: ContactEvent| {
            use_case
                .handle_event(&context, UseCaseEvent::Contact(Box::new(event)))
                .unwrap();
        };
        // a path change is a change of the bucket, not of the contact
        let detour = contact(&[0x02, 0x01]);
        fire(
            &mut use_case,
            ContactEvent::Updated {
                new: Box::new(detour),
                old: Box::new(neighbor.clone()),
            },
        );
        let index = context
            .routing_table()
            .get_bucket_index(&NodeId::with_lsb(1));
        assert_eq!(drain(&mut buckets), [MonitorEvent::Bucket(index)]);
        assert!(drain(&mut contacts).is_empty());

        // a split
        fire(&mut use_case, ContactEvent::BucketUpdated(3));
        fire(&mut use_case, ContactEvent::NewBucket(4));
        assert_eq!(
            drain(&mut buckets),
            [MonitorEvent::Bucket(3), MonitorEvent::Bucket(4)]
        );
        assert!(drain(&mut contacts).is_empty());

        // only the contact subscriber learns about the new contact as such
        let other = contact(&[0x01, 0x02]);
        fire(&mut use_case, ContactEvent::New(other.clone()));
        assert_eq!(
            drain(&mut contacts),
            [MonitorEvent::Contact(OverlayContactEvent::Valid(
                (&other).into()
            ))]
        );
        assert_eq!(drain(&mut buckets).len(), 1);
    }

    #[test]
    fn monitor_underlay() {
        let _clock = crate::tests::TestClock::new();
        let context = context([]);
        let mut use_case = NorthboundInterface::default();
        let mut contacts = monitor(&mut use_case, &context, MonitorSelection::CONTACTS);
        let mut underlay = monitor(
            &mut use_case,
            &context,
            MonitorSelection {
                underlay: true,
                ..MonitorSelection::default()
            },
        );
        let [MonitorEvent::UnderlayNeighborTable(initial)] = &drain(&mut underlay)[..] else {
            panic!("expected the underlay neighbor table");
        };
        assert!(initial.neighbors.is_empty());

        let changed = |use_case: &mut NorthboundInterface<TestContext, 20>| {
            use_case
                .handle_event(&context, UseCaseEvent::Vicinity(VicinityEvent::SSNChanged))
                .unwrap();
        };
        let ulnid = UnderlayNeighborId {
            interface_id: 1.try_into().unwrap(),
            connection_id: 0.into(),
        };
        context.uln_table_mut().insert(NodeId::with_lsb(1), ulnid);
        changed(&mut use_case);
        let [MonitorEvent::UnderlayNeighborTable(table)] = &drain(&mut underlay)[..] else {
            panic!("expected the changed underlay neighbor table");
        };
        assert_eq!(table.neighbors.len(), 1);

        // nothing changed
        changed(&mut use_case);
        assert!(drain(&mut underlay).is_empty());
        assert!(drain(&mut contacts).is_empty());
    }

    #[test]
    fn underlay_neighbor_table_view() {
        let ctx = context([]);
        let ulnid = |interface: u32, connection: u32| UnderlayNeighborId {
            interface_id: interface.try_into().unwrap(),
            connection_id: connection.into(),
        };
        {
            let mut table = ctx.uln_table_mut();
            table.insert(NodeId::with_lsb(2), ulnid(3, 7));
            table.insert(NodeId::with_lsb(1), ulnid(4, 0));
            assert!(table.confirm(NodeId::with_lsb(1), ulnid(4, 0)));
        }
        let mut use_case = NorthboundInterface::<_, 20>::default();
        let view = request(
            &mut use_case,
            &ctx,
            NorthboundRequest::UnderlayNeighborTable,
        );
        assert_eq!(
            view.state_seq_nr,
            u32::from(*ctx.uln_table().state_seq_nr())
        );
        assert_eq!(
            view.neighbors,
            [
                UnderlayNeighborView {
                    id: NodeId::with_lsb(1),
                    interface_id: 4,
                    connection_id: 0,
                    state: UnderlayNeighborStateView::Bidirectional,
                },
                UnderlayNeighborView {
                    id: NodeId::with_lsb(2),
                    interface_id: 3,
                    connection_id: 7,
                    state: UnderlayNeighborStateView::Tentative,
                },
            ]
        );
    }

    #[test]
    fn vicinity_graph_view() {
        let ctx = context([]);
        let ssn = |ssn: u32| SafeStateSeqNr::try_from(ssn).unwrap();
        {
            let mut graph = ctx.vicinity_graph_mut();
            let root = NodeId::with_lsb(ROOT);
            graph.insert(NodeId::with_lsb(2), &root, ssn(5)).unwrap();
            graph
                .insert(NodeId::with_lsb(1), &NodeId::with_lsb(2), ssn(7))
                .unwrap();
            graph
                .entry_mut(&NodeId::with_lsb(2))
                .unwrap()
                .update_synced_ssn(ssn(5));
        }
        let mut use_case = NorthboundInterface::<_, 20>::default();
        let view = request(&mut use_case, &ctx, NorthboundRequest::VicinityGraph);
        assert_eq!(view.root, NodeId::with_lsb(ROOT));
        assert_eq!(
            view.nodes,
            [
                VicinityNodeView {
                    id: NodeId::with_lsb(1),
                    distance: Some(2),
                    observed_ssn: Some(7),
                    synced_ssn: None,
                    neighbors: vec![NodeId::with_lsb(2)],
                },
                VicinityNodeView {
                    id: NodeId::with_lsb(2),
                    distance: Some(1),
                    observed_ssn: Some(5),
                    synced_ssn: Some(5),
                    neighbors: vec![NodeId::with_lsb(1), NodeId::with_lsb(ROOT)],
                },
                VicinityNodeView {
                    id: NodeId::with_lsb(ROOT),
                    distance: Some(0),
                    observed_ssn: None,
                    synced_ssn: None,
                    neighbors: vec![NodeId::with_lsb(2)],
                },
            ]
        );
    }
}
