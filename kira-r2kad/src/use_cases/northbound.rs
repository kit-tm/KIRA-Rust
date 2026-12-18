//! Northbound interface of R²/KAD for overlay applications such as the
//! distributed hash table (DHT) module.
//!
//! Similar to the northbound interface of an SDN controller, it exposes the
//! routing state and routing decisions of R²/KAD to the layer above, without
//! letting applications modify them.
//!
//! Queries are answered by the methods of [R2Kad](crate::R2Kad), e.g.
//! [closest](crate::R2Kad::closest), from the state as of the last input or timeout.
//! Changes of the routing state are notified to [subscriptions](Subscription) by
//! [Output::Notification](crate::Output::Notification)s.

use std::{
    collections::HashMap,
    convert::Infallible,
    fmt::Debug,
    marker::PhantomData,
    ops::Deref,
};

use derive_more::Display;

use crate::{
    domain::{
        Contact,
        NodeId,
        RoutingTable,
        ULNState,
        ULNTable,
        UnderlayNeighborId,
        VicinityGraph,
        northbound::{
            RoutingTableView,
            UnderlayNeighborTableView,
        },
    },
    use_cases::{
        ContactEvent,
        EventHandler,
        ReactiveUseCaseState,
        UseCase,
        UseCaseContext,
        UseCaseEvent,
        UseCaseRuntime,
        VicinityEvent,
    },
};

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

/// Result of a [next hop](crate::R2Kad::next_hop) query.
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

/// What a subscriber of [MonitorRoutingTable](Subscription::MonitorRoutingTable) is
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

/// A notification of [MonitorRoutingTable](Subscription::MonitorRoutingTable).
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

/// Identifies a [Subscription] until it is ended by [Input::Unsubscribe](crate::Input::Unsubscribe).
///
/// Chosen by the driver: unique among its subscriptions that weren't ended yet.
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubscriptionId(pub u64);

/// Subscriptions of overlay applications to KIRA.
///
/// Notified by [Output::Notification](crate::Output::Notification)s with the
/// [SubscriptionId] given by [Input::Subscribe](crate::Input::Subscribe) until it is ended by
/// [Input::Unsubscribe](crate::Input::Unsubscribe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subscription {
    /// Changes of the routing state given by `selection`.
    ///
    /// If `initial` is set, the current state is notified first (see [MonitorEvent]).
    MonitorRoutingTable {
        initial: bool,
        selection: MonitorSelection,
    },
}

/// Up to `n` valid contacts strictly ordered by XOR distance to `key`.
///
/// This node itself is never part of the result.
pub(crate) fn closest<C, const BUCKET_SIZE: usize>(
    context: &C,
    key: &NodeId,
    n: usize,
) -> Vec<OverlayContact>
where
    C: UseCaseContext,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
{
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

/// The next overlay hop towards `key` as chosen by R²/KAD's routing.
pub(crate) fn next_hop<C, const BUCKET_SIZE: usize>(context: &C, key: &NodeId) -> NextHop
where
    C: UseCaseContext,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
{
    match context.routing_table().next_hop(key) {
        Some(contact) => NextHop::Contact((&contact).into()),
        None => NextHop::Local,
    }
}

/// The contact with the given [NodeId] if it is known.
pub(crate) fn contact<C, const BUCKET_SIZE: usize>(
    context: &C,
    id: &NodeId,
) -> Option<OverlayContact>
where
    C: UseCaseContext,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
{
    context
        .routing_table()
        .contact(id)
        .map(OverlayContact::from)
}

/// Use case serving the [subscriptions](Subscription) of overlay applications.
///
/// Notifies the subscribers by [Output::Notification](crate::Output::Notification)s.
#[derive(Debug)]
pub struct NorthboundInterface<C, const BUCKET_SIZE: usize> {
    _c: PhantomData<C>,
    state: ReactiveUseCaseState,
    subscribers: Vec<Subscriber>,
    /// The underlay neighbor table last sent to the subscribers.
    underlay: Option<UnderlayNeighborTableView>,
}

/// A subscriber of [MonitorRoutingTable](Subscription::MonitorRoutingTable).
#[derive(Debug)]
struct Subscriber {
    id: SubscriptionId,
    selection: MonitorSelection,
}

impl<C, const BUCKET_SIZE: usize> NorthboundInterface<C, BUCKET_SIZE> {
    /// Number of active subscriptions to the routing state.
    pub fn subscribers(&self) -> usize {
        self.subscribers.len()
    }

    fn unsubscribe(&mut self, id: SubscriptionId) {
        self.subscribers.retain(|subscriber| subscriber.id != id);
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
    C::Runtime: UseCaseRuntime,
    for<'a> C::RoutingTable: RoutingTable<'a, BUCKET_SIZE>,
    C::UnderlayNeighborTable:
        ULNTable + Deref<Target = HashMap<NodeId, (UnderlayNeighborId, ULNState)>>,
    C::VicinityGraph: VicinityGraph,
{
    /// Notifies the event built by `event` to the subscribers that selected it.
    fn notify(
        &self,
        context: &C,
        selected: impl Fn(&MonitorSelection) -> bool,
        event: impl FnOnce() -> MonitorEvent,
    ) {
        if !self.subscribers.iter().any(|s| selected(&s.selection)) {
            return;
        }
        let event = event();
        log::trace!(target: "northbound", "Notify subscribers: {event:?}");
        for subscriber in self.subscribers.iter().filter(|s| selected(&s.selection)) {
            context.runtime().notify(subscriber.id, event.clone());
        }
    }

    fn subscribe(&mut self, context: &C, id: SubscriptionId, subscription: Subscription) {
        let Subscription::MonitorRoutingTable { initial, selection } = subscription;
        debug_assert!(
            self.subscribers.iter().all(|s| s.id != id),
            "the driver should choose unique subscription ids"
        );
        // the driver reused the id: the new subscription replaces the old one
        self.unsubscribe(id);
        if initial {
            self.initial(context, id, selection);
        }
        self.subscribers.push(Subscriber { id, selection });
    }

    /// Notifies the current state selected by `selection` to a new subscriber.
    ///
    /// Without [buckets](MonitorSelection::buckets), the routing table is a flat list of the
    /// valid contacts, so that applications don't have to reason about buckets.
    fn initial(&mut self, context: &C, id: SubscriptionId, selection: MonitorSelection) {
        let runtime = context.runtime();
        if selection.buckets {
            let view = super::views::routing_table_view::<_, BUCKET_SIZE>(
                *context.root_id(),
                &*context.routing_table(),
            );
            runtime.notify(id, MonitorEvent::RoutingTable(view));
        } else if selection.contacts {
            let routing_table = context.routing_table();
            let snapshot = routing_table
                .iter()
                .filter(|contact| contact.is_valid())
                .map(|contact| MonitorEvent::Contact(OverlayContactEvent::Valid(contact.into())));
            for event in snapshot {
                runtime.notify(id, event);
            }
        }
        if selection.underlay {
            let view = self.underlay_view(context);
            // later changes are compared with the table the subscribers know
            if !self.subscribers.iter().any(|s| s.selection.underlay) {
                self.underlay = Some(view.clone());
            }
            runtime.notify(id, MonitorEvent::UnderlayNeighborTable(view));
        }
    }

    fn underlay_view(&self, context: &C) -> UnderlayNeighborTableView {
        super::views::underlay_neighbor_table_view(&*context.uln_table())
    }

    /// Notifies the subscribers about a change of the routing table.
    fn contact_changed(&self, context: &C, event: &ContactEvent) {
        if let Some(event) = OverlayContactEvent::from_contact_event(event) {
            self.notify(context, |s| s.contacts, || MonitorEvent::Contact(event));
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
            self.notify(context, |s| s.buckets, || MonitorEvent::Bucket(index));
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
        self.notify(
            context,
            |s| s.underlay,
            || MonitorEvent::UnderlayNeighborTable(view),
        );
    }
}

impl<C, const BUCKET_SIZE: usize> EventHandler for NorthboundInterface<C, BUCKET_SIZE>
where
    C: UseCaseContext,
    C::Runtime: UseCaseRuntime,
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
            UseCaseEvent::Subscribe(id, subscription) => self.subscribe(context, id, subscription),
            UseCaseEvent::Unsubscribe(id) => self.unsubscribe(id),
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
    C::Runtime: UseCaseRuntime,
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
    use super::*;
    use crate::{
        Output,
        context::{
            ContextConfig,
            SyncContext,
        },
        domain::{
            NodeNumberEstimate,
            NotViaStateList,
            Path,
            SafeStateSeqNr,
            northbound::{
                UnderlayNeighborStateView,
                UnderlayNeighborView,
                VicinityNodeView,
            },
            routing_table::SingleBucketRT,
            underlay_neighbor_table::InMemoryULNTable,
            vicinity::vicinity_graph::PetVicinityGraph,
        },
        runtime::testing::TestingUseCaseRuntime,
        use_cases::views,
    };

    type TestContext = SyncContext<
        SingleBucketRT<20>,
        TestingUseCaseRuntime,
        (),
        InMemoryULNTable,
        PetVicinityGraph,
    >;

    const ROOT: u8 = 0x10;
    const CONTACTS: SubscriptionId = SubscriptionId(1);
    const BUCKETS: SubscriptionId = SubscriptionId(2);
    const UNDERLAY: SubscriptionId = SubscriptionId(3);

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
            node_number_estimate: NodeNumberEstimate::new(),
            routing_table,
            uln_table: InMemoryULNTable::new(),
            insertion_strategy: (),
            runtime: TestingUseCaseRuntime::default(),
            vicinity_graph: PetVicinityGraph::new(root_id),
        })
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

        let closest = closest::<_, 20>(&context, &NodeId::with_lsb(0x07), 3);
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
    }

    #[test]
    fn next_hop() {
        let _clock = crate::tests::TestClock::new();
        let context = context([contact(&[0x01]), contact(&[0x01, 0x30])]);

        // root (0x10) is closest to itself
        let local = super::next_hop::<_, 20>(&context, &NodeId::with_lsb(0x11));
        assert_eq!(local, NextHop::Local);

        let remote = super::next_hop::<_, 20>(&context, &NodeId::with_lsb(0x31));
        let NextHop::Contact(remote) = remote else {
            panic!("expected next hop contact, got {remote:?}");
        };
        assert_eq!(remote.id, NodeId::with_lsb(0x30));
    }

    #[test]
    fn contact_lookup() {
        let _clock = crate::tests::TestClock::new();
        let context = context([contact(&[0x01])]);

        let known = super::contact::<_, 20>(&context, &NodeId::with_lsb(0x01));
        assert_eq!(known.map(|c| c.id), Some(NodeId::with_lsb(0x01)));

        let unknown = super::contact::<_, 20>(&context, &NodeId::with_lsb(0x02));
        assert_eq!(unknown, None);
    }

    /// Subscribes `id` to the routing state selected by `selection`.
    fn subscribe(
        use_case: &mut NorthboundInterface<TestContext, 20>,
        context: &TestContext,
        id: SubscriptionId,
        selection: MonitorSelection,
    ) {
        let subscription = Subscription::MonitorRoutingTable {
            initial: true,
            selection,
        };
        use_case
            .handle_event(context, UseCaseEvent::Subscribe(id, subscription))
            .unwrap();
    }

    /// The notifications since the last call.
    fn notifications(context: &TestContext) -> Vec<(SubscriptionId, MonitorEvent)> {
        context
            .runtime()
            .output()
            .map(|output| match output {
                Output::Notification { id, event } => (id, event),
                other => panic!("expected only notifications, got {other:?}"),
            })
            .collect()
    }

    /// The events notified to `id`.
    fn of(
        notifications: &[(SubscriptionId, MonitorEvent)],
        id: SubscriptionId,
    ) -> Vec<MonitorEvent> {
        notifications
            .iter()
            .filter(|(subscription, _)| *subscription == id)
            .map(|(_, event)| event.clone())
            .collect()
    }

    fn fire(
        use_case: &mut NorthboundInterface<TestContext, 20>,
        context: &TestContext,
        event: ContactEvent,
    ) {
        use_case
            .handle_event(context, UseCaseEvent::Contact(Box::new(event)))
            .unwrap();
    }

    #[test]
    fn monitor_contacts() {
        let _clock = crate::tests::TestClock::new();
        let neighbor = contact(&[0x01]);
        let context = context([neighbor.clone()]);
        let mut use_case = NorthboundInterface::default();

        subscribe(
            &mut use_case,
            &context,
            CONTACTS,
            MonitorSelection::CONTACTS,
        );
        // initial snapshot
        let valid =
            |contact: &Contact| MonitorEvent::Contact(OverlayContactEvent::Valid(contact.into()));
        assert_eq!(notifications(&context), [(CONTACTS, valid(&neighbor))]);

        // new valid contact
        let other = contact(&[0x01, 0x02]);
        fire(&mut use_case, &context, ContactEvent::New(other.clone()));
        assert_eq!(notifications(&context), [(CONTACTS, valid(&other))]);

        // proposed contacts are not reported
        fire(
            &mut use_case,
            &context,
            ContactEvent::Proposed(other.clone()),
        );
        assert!(notifications(&context).is_empty());

        // valid -> invalid
        let mut invalid = other.clone();
        invalid.set_invalid(NotViaStateList::default());
        fire(
            &mut use_case,
            &context,
            ContactEvent::Updated {
                new: Box::new(invalid.clone()),
                old: Box::new(other.clone()),
            },
        );
        assert_eq!(
            notifications(&context),
            [(
                CONTACTS,
                MonitorEvent::Contact(OverlayContactEvent::Invalid((&invalid).into()))
            )]
        );

        // invalid -> valid
        fire(
            &mut use_case,
            &context,
            ContactEvent::Updated {
                new: Box::new(other.clone()),
                old: Box::new(invalid.clone()),
            },
        );
        assert_eq!(notifications(&context), [(CONTACTS, valid(&other))]);

        // valid -> valid (e.g. path change) is only a change of the buckets
        fire(
            &mut use_case,
            &context,
            ContactEvent::Updated {
                new: Box::new(other.clone()),
                old: Box::new(other.clone()),
            },
        );
        assert!(notifications(&context).is_empty());

        // replaced
        let replacement = contact(&[0x01, 0x03]);
        fire(
            &mut use_case,
            &context,
            ContactEvent::Updated {
                new: Box::new(replacement.clone()),
                old: Box::new(other.clone()),
            },
        );
        assert_eq!(
            notifications(&context),
            [(
                CONTACTS,
                MonitorEvent::Contact(OverlayContactEvent::Replaced {
                    old: (&other).into(),
                    new: (&replacement).into(),
                })
            )]
        );

        // removed
        fire(
            &mut use_case,
            &context,
            ContactEvent::Removed(replacement.clone()),
        );
        assert_eq!(
            notifications(&context),
            [(
                CONTACTS,
                MonitorEvent::Contact(OverlayContactEvent::Removed((&replacement).into()))
            )]
        );

        // no notifications after the subscription ended
        use_case
            .handle_event(&context, UseCaseEvent::Unsubscribe(CONTACTS))
            .unwrap();
        assert_eq!(use_case.subscribers(), 0);
        fire(&mut use_case, &context, ContactEvent::Removed(neighbor));
        assert!(notifications(&context).is_empty());
    }

    #[test]
    fn unsubscribe_unknown_is_a_noop() {
        let context = context([]);
        let mut use_case = NorthboundInterface::default();
        subscribe(
            &mut use_case,
            &context,
            CONTACTS,
            MonitorSelection::CONTACTS,
        );

        use_case
            .handle_event(&context, UseCaseEvent::Unsubscribe(BUCKETS))
            .unwrap();
        assert_eq!(use_case.subscribers(), 1);
    }

    #[test]
    fn subscription_without_initial_state() {
        let _clock = crate::tests::TestClock::new();
        let context = context([contact(&[0x01])]);
        let mut use_case = NorthboundInterface::default();
        let subscription = Subscription::MonitorRoutingTable {
            initial: false,
            selection: MonitorSelection::CONTACTS,
        };
        use_case
            .handle_event(&context, UseCaseEvent::Subscribe(CONTACTS, subscription))
            .unwrap();
        assert!(notifications(&context).is_empty());
        assert_eq!(use_case.subscribers(), 1);
    }

    #[test]
    fn monitor_buckets() {
        let _clock = crate::tests::TestClock::new();
        let neighbor = contact(&[0x01]);
        let context = context([neighbor.clone()]);
        let mut use_case = NorthboundInterface::default();
        subscribe(
            &mut use_case,
            &context,
            CONTACTS,
            MonitorSelection::CONTACTS,
        );
        subscribe(
            &mut use_case,
            &context,
            BUCKETS,
            MonitorSelection {
                buckets: true,
                ..MonitorSelection::default()
            },
        );

        // the routing table with its buckets instead of the flat list of contacts
        let initial = notifications(&context);
        let [MonitorEvent::RoutingTable(table)] = &of(&initial, BUCKETS)[..] else {
            panic!("expected the routing table");
        };
        assert_eq!(table.root, NodeId::with_lsb(ROOT));
        assert_eq!(of(&initial, CONTACTS).len(), 1);

        // a path change is a change of the bucket, not of the contact
        let detour = contact(&[0x02, 0x01]);
        fire(
            &mut use_case,
            &context,
            ContactEvent::Updated {
                new: Box::new(detour),
                old: Box::new(neighbor.clone()),
            },
        );
        let index = context
            .routing_table()
            .get_bucket_index(&NodeId::with_lsb(1));
        assert_eq!(
            notifications(&context),
            [(BUCKETS, MonitorEvent::Bucket(index))]
        );

        // a split
        fire(&mut use_case, &context, ContactEvent::BucketUpdated(3));
        fire(&mut use_case, &context, ContactEvent::NewBucket(4));
        assert_eq!(
            notifications(&context),
            [
                (BUCKETS, MonitorEvent::Bucket(3)),
                (BUCKETS, MonitorEvent::Bucket(4))
            ]
        );

        // only the contact subscriber learns about the new contact as such
        let other = contact(&[0x01, 0x02]);
        fire(&mut use_case, &context, ContactEvent::New(other.clone()));
        let changed = notifications(&context);
        assert_eq!(
            of(&changed, CONTACTS),
            [MonitorEvent::Contact(OverlayContactEvent::Valid(
                (&other).into()
            ))]
        );
        assert_eq!(of(&changed, BUCKETS).len(), 1);
    }

    #[test]
    fn monitor_underlay() {
        let _clock = crate::tests::TestClock::new();
        let context = context([]);
        let mut use_case = NorthboundInterface::default();
        subscribe(
            &mut use_case,
            &context,
            CONTACTS,
            MonitorSelection::CONTACTS,
        );
        subscribe(
            &mut use_case,
            &context,
            UNDERLAY,
            MonitorSelection {
                underlay: true,
                ..MonitorSelection::default()
            },
        );
        let [(UNDERLAY, MonitorEvent::UnderlayNeighborTable(initial))] =
            &notifications(&context)[..]
        else {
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
        let [(UNDERLAY, MonitorEvent::UnderlayNeighborTable(table))] = &notifications(&context)[..]
        else {
            panic!("expected the changed underlay neighbor table");
        };
        assert_eq!(table.neighbors.len(), 1);

        // nothing changed
        changed(&mut use_case);
        assert!(notifications(&context).is_empty());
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
        let view = views::underlay_neighbor_table_view(&*ctx.uln_table());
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
        let view = views::vicinity_graph_view(NodeId::with_lsb(ROOT), &*ctx.vicinity_graph());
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
