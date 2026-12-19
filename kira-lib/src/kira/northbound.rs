//! Requests of overlay applications to the
//! [northbound interface](kira_r2kad::use_cases::northbound) of R²/KAD over [Tokio](tokio)
//! channels.
//!
//! The KIRA loop answers queries with the methods of [R2Kad](kira_r2kad::R2Kad) and keeps the
//! [Subscriber]s of the subscriptions, which R²/KAD only knows by their [SubscriptionId].

use std::collections::HashMap;

use kira_r2kad::{
    domain::{
        NodeId,
        northbound::{
            KeyRouteView,
            RoutingTableView,
            UnderlayNeighborTableView,
            VicinityGraphView,
        },
    },
    use_cases::northbound::{
        MonitorEvent,
        MonitorSelection,
        NextHop,
        OverlayContact,
        SubscriptionId,
    },
};
use tokio::sync::{
    mpsc::{
        self,
        error::TrySendError,
    },
    oneshot,
};

/// Channel answering a [NorthboundRequest].
///
/// Dropped without an answer if R²/KAD stopped.
pub type Responder<T> = oneshot::Sender<T>;

/// Channel notifying a subscriber of [MonitorRoutingTable](NorthboundRequest::MonitorRoutingTable).
///
/// The subscription ends as soon as the receiver is dropped, or if the subscriber falls
/// [SUBSCRIBER_BUFFER] notifications behind. Create it with [subscriber_channel].
pub type Subscriber = mpsc::Sender<MonitorEvent>;

/// Notifications a subscriber may fall behind before its subscription ends.
///
/// Holds the initial state of the routing table, one notification per valid contact, so a
/// subscriber that stops reading can't grow the memory of kirad without bound.
pub const SUBSCRIBER_BUFFER: usize = 4096;

/// Creates the channel of a [Subscriber].
pub fn subscriber_channel() -> (Subscriber, mpsc::Receiver<MonitorEvent>) {
    mpsc::channel(SUBSCRIBER_BUFFER)
}

/// Requests of overlay applications to KIRA.
#[derive(Debug)]
#[allow(missing_docs)]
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
    MonitorRoutingTable {
        initial: bool,
        selection: MonitorSelection,
        subscriber: Subscriber,
    },
    /// The routing table of this node with its buckets, e.g. for diagnostics.
    RoutingTable(Responder<RoutingTableView>),
    /// The underlay neighbor table of this node, e.g. for diagnostics.
    UnderlayNeighborTable(Responder<UnderlayNeighborTableView>),
    /// The vicinity graph of this node, e.g. for diagnostics.
    VicinityGraph(Responder<VicinityGraphView>),
    /// Where the forwarding tier routes packets to the KeyIP of `key` (key-based routing).
    KeyRoute {
        key: NodeId,
        responder: Responder<KeyRouteView>,
    },
}

/// The [Subscriber]s of the subscriptions of R²/KAD.
#[derive(Debug, Default)]
pub(super) struct Subscriptions {
    subscribers: HashMap<SubscriptionId, Subscriber>,
    next_id: u64,
    /// Subscriptions whose receiver was dropped, to be ended at R²/KAD.
    gone: Vec<SubscriptionId>,
}

impl Subscriptions {
    /// Registers `subscriber` under a new [SubscriptionId].
    pub(super) fn subscribe(&mut self, subscriber: Subscriber) -> SubscriptionId {
        let id = SubscriptionId(self.next_id);
        self.next_id += 1;
        self.subscribers.insert(id, subscriber);
        id
    }

    /// Notifies the subscriber of `id`, which is gone if its receiver was dropped or it fell
    /// [SUBSCRIBER_BUFFER] notifications behind.
    ///
    /// Notifications of unknown subscriptions are dropped: R²/KAD may notify a gone
    /// subscription until it handled its end.
    pub(super) fn notify(&mut self, id: SubscriptionId, event: MonitorEvent) {
        let Some(subscriber) = self.subscribers.get(&id) else {
            return;
        };
        match subscriber.try_send(event) {
            Ok(()) => return,
            Err(TrySendError::Full(_)) => tracing::warn!(
                target: "kira",
                subscription_id=%id,
                reason="the subscriber fell {SUBSCRIBER_BUFFER} notifications behind",
                "Ending subscription"
            ),
            Err(TrySendError::Closed(_)) => {}
        }
        self.subscribers.remove(&id);
        self.gone.push(id);
    }

    /// The subscriptions that are gone since the last call.
    pub(super) fn take_gone(&mut self) -> Vec<SubscriptionId> {
        std::mem::take(&mut self.gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscriptions_get_unique_ids() {
        let mut subscriptions = Subscriptions::default();
        let (subscriber, _events) = subscriber_channel();
        let a = subscriptions.subscribe(subscriber.clone());
        let b = subscriptions.subscribe(subscriber);
        assert_ne!(a, b);
    }

    #[test]
    fn notifies_until_the_receiver_is_dropped() {
        let mut subscriptions = Subscriptions::default();
        let (subscriber, mut events) = subscriber_channel();
        let id = subscriptions.subscribe(subscriber);

        subscriptions.notify(id, MonitorEvent::Bucket(1));
        assert_eq!(events.try_recv().unwrap(), MonitorEvent::Bucket(1));
        assert!(subscriptions.take_gone().is_empty());

        drop(events);
        subscriptions.notify(id, MonitorEvent::Bucket(2));
        assert_eq!(subscriptions.take_gone(), [id]);
        // ended only once
        subscriptions.notify(id, MonitorEvent::Bucket(3));
        assert!(subscriptions.take_gone().is_empty());
    }

    #[test]
    fn a_subscriber_falling_behind_is_gone() {
        let mut subscriptions = Subscriptions::default();
        let (subscriber, mut events) = subscriber_channel();
        let id = subscriptions.subscribe(subscriber);

        for _ in 0..SUBSCRIBER_BUFFER {
            subscriptions.notify(id, MonitorEvent::Bucket(1));
        }
        assert!(subscriptions.take_gone().is_empty());
        subscriptions.notify(id, MonitorEvent::Bucket(2));
        assert_eq!(subscriptions.take_gone(), [id]);
        // the notifications before stay readable, then the stream ends
        let mut received = 0;
        while events.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, SUBSCRIBER_BUFFER);
    }

    #[test]
    fn notifications_of_unknown_subscriptions_are_dropped() {
        let mut subscriptions = Subscriptions::default();
        subscriptions.notify(SubscriptionId(7), MonitorEvent::Bucket(1));
        assert!(subscriptions.take_gone().is_empty());
    }
}
