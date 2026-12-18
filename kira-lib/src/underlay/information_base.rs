//! State and data storage of information collected about underlay connections.
//!
//! The main struct is the [UnderlayInformationBase].

use std::{
    collections::{
        HashMap,
        HashSet,
        hash_map::Entry,
    },
    time::{
        Duration,
        Instant,
    },
};

use derive_more::derive::{
    Display,
    Error,
};
use kira_forwarding::underlay::UnderlayNeighborInformation;

pub use super::{
    connection::UnderlayObserverConnection,
    handle::UnderlayObserverHandle,
};
use crate::domain::underlay::{
    ConnectionId,
    Interface,
    InterfaceId,
    UnderlayNeighbor,
    UnderlayNeighborId,
};

/// Interface of [UnderlayNeighbor] identified by the [InterfaceId] is down.
#[derive(Debug, Display, Clone, Error, PartialEq, Eq)]
#[display("Interface {_0} that is used by the underlay neighbor is down")]
pub struct UnderlayNeighborInterfaceDownError(#[error(ignore)] pub InterfaceId);

#[derive(Debug)]
struct InterfaceState {
    interface: Interface,

    next_cid: ConnectionId,
    neighbors: HashSet<ConnectionId>,
}

impl InterfaceState {
    /// Returns a list of all underlay neighbors connected via this [Interface].
    pub fn neighbors(&self) -> impl Iterator<Item = UnderlayNeighborId> {
        self.neighbors
            .iter()
            .copied()
            .map(|connection_id| UnderlayNeighborId {
                interface_id: *self.interface.interface_id(),
                connection_id,
            })
    }

    /// Converts the [Interface] into all underlay neighbors connected via itself.
    pub fn into_neighbors(self) -> impl Iterator<Item = UnderlayNeighborId> {
        self.neighbors
            .into_iter()
            .map(move |connection_id| UnderlayNeighborId {
                interface_id: *self.interface.interface_id(),
                connection_id,
            })
    }
}

impl InterfaceState {
    /// A [ConnectionId] no neighbor on this interface uses.
    ///
    /// The ids wrap around on overflow skipping in use [ConnectionId]s.
    fn allocate_cid(&mut self) -> ConnectionId {
        // terminates as an interface never has 2^32 neighbors
        let mut cid = self.next_cid;
        while self.neighbors.contains(&cid) {
            cid = ConnectionId(cid.0.wrapping_add(1));
        }
        self.next_cid = ConnectionId(cid.0.wrapping_add(1));
        cid
    }
}

impl From<Interface> for InterfaceState {
    fn from(interface: Interface) -> Self {
        InterfaceState {
            interface,
            next_cid: ConnectionId(0),
            neighbors: HashSet::new(),
        }
    }
}

/// Manages all [underlay data](crate::domain::underlay).
///
/// This struct is usually accessed by message parsing using the [UnderlayObserverHandle].
#[derive(Debug, Default)]
pub struct UnderlayInformationBase {
    neighbors: HashMap<UnderlayNeighborId, RegisteredNeighbor>,
    neighbor_ids: HashMap<UnderlayNeighbor, UnderlayNeighborId>,
    interfaces: HashMap<InterfaceId, InterfaceState>,
}

#[derive(Debug)]
struct RegisteredNeighbor {
    neighbor: UnderlayNeighbor,
    /// When the last message of the neighbor was received.
    last_heard: Instant,
}

impl UnderlayInformationBase {
    #![allow(missing_docs)]

    pub fn get_information(
        &self,
        ulnid: &UnderlayNeighborId,
    ) -> Option<UnderlayNeighborInformation> {
        let Some(RegisteredNeighbor { neighbor, .. }) = self.neighbors.get(ulnid) else {
            log::warn!(target: "underlay_observer::information_base", "neighbor id is unknown: {ulnid:?}");
            return None;
        };
        let InterfaceState { interface, .. } = self
            .interfaces
            .get(neighbor.interface_id())
            .expect("neighbors of an interface are removed when it goes down");

        let info = neighbor.information(interface);
        log::trace!(target: "underlay_observer::information_base", "get_information {ulnid}: {info:?}");
        Some(info)
    }

    /// Registers `neighbor`, heard from at `now`, if it isn't known yet.
    pub fn register_neighbor(
        &mut self,
        neighbor: UnderlayNeighbor,
        now: Instant,
    ) -> Result<UnderlayNeighborId, UnderlayNeighborInterfaceDownError> {
        if let Some(ulnid) = self.neighbor_ids.get(&neighbor) {
            log::trace!(target: "underlay_observer", "Underlay Neighbor {neighbor:?} already registered: {ulnid:?}");
            if let Some(registered) = self.neighbors.get_mut(ulnid) {
                registered.last_heard = now;
            }
            return Ok(*ulnid);
        }

        // interface of the underlay neighbor
        let interface_state = self
            .interfaces
            .get_mut(neighbor.interface_id())
            .ok_or(UnderlayNeighborInterfaceDownError(*neighbor.interface_id()))?;

        let connection_id = interface_state.allocate_cid();
        interface_state.neighbors.insert(connection_id);
        let ulnid = UnderlayNeighborId {
            interface_id: *neighbor.interface_id(),
            connection_id,
        };
        assert!(
            self.neighbors
                .insert(
                    ulnid,
                    RegisteredNeighbor {
                        neighbor,
                        last_heard: now,
                    },
                )
                .is_none(),
            "allocated ConnectionIds are unused"
        );
        assert!(
            self.neighbor_ids.insert(neighbor, ulnid).is_none(),
            "only unknown neighbors are registered"
        );

        log::debug!(
            target: "underlay_observer::information_base",
            "underlay neighbor registered: {ulnid:?} -> {neighbor:?}",
        );
        Ok(ulnid)
    }

    pub fn unregister_neighbor(&mut self, ulnid: &UnderlayNeighborId) -> Option<UnderlayNeighbor> {
        log::trace!(target: "underlay_observer::information_base", "Unregistering neighbor: {ulnid:?}");

        let RegisteredNeighbor { neighbor, .. } = self.neighbors.remove(ulnid)?;
        assert_eq!(self.neighbor_ids.remove(&neighbor), Some(*ulnid));
        assert!(
            self.interfaces
                .get_mut(&ulnid.interface_id)
                .expect("neighbors of an interface are removed when it goes down")
                .neighbors
                .remove(&ulnid.connection_id),
            "a neighbor is registered at its interface"
        );

        Some(neighbor)
    }

    /// Unregisters the neighbors not heard from for longer than `timeout` until `now`.
    ///
    /// Returns the unregistered neighbors.
    pub fn collect_neighbors(
        &mut self,
        now: Instant,
        timeout: Duration,
    ) -> Vec<UnderlayNeighborId> {
        let expired: Vec<_> = self
            .neighbors
            .iter()
            .filter(|(_, registered)| {
                now.saturating_duration_since(registered.last_heard) > timeout
            })
            .map(|(ulnid, _)| *ulnid)
            .collect();
        for ulnid in &expired {
            log::debug!(target: "underlay_observer::information_base", "underlay neighbor expired: {ulnid:?}");
            self.unregister_neighbor(ulnid);
        }
        expired
    }

    /// Sets the state of the interface to "down".
    ///
    /// Returns a list of all neighbors effected.
    pub fn interface_down(
        &mut self,
        interface_id: &InterfaceId,
    ) -> Option<impl Iterator<Item = UnderlayNeighborId>> {
        let interface_state = self.interfaces.remove(interface_id)?;

        log::debug!(target: "underlay_observer::information_base", "Downing all neighbors of interface: {interface_id}");
        for ulnid in interface_state.neighbors() {
            let RegisteredNeighbor { neighbor, .. } = self
                .neighbors
                .remove(&ulnid)
                .expect("the neighbors of an interface are registered");
            assert_eq!(self.neighbor_ids.remove(&neighbor), Some(ulnid));

            log::trace!(target: "underlay_observer::information_base", "Unregistering neighbor: {ulnid:?}");
        }

        Some(interface_state.into_neighbors())
    }

    /// Sets the state of the interface to "up".
    ///
    /// Returns if the operation changed to interface from "down" to "up".
    pub fn interface_up(&mut self, interface: Interface) -> bool {
        log::debug!(target: "underlay_observer::information_base", "Interface is up: {interface:?}");
        match self.interfaces.entry(*interface.interface_id()) {
            Entry::Occupied(mut entry) => {
                let InterfaceState {
                    interface: existing_interface,
                    ..
                } = entry.get_mut();

                assert_eq!(
                    interface.interface_id(),
                    existing_interface.interface_id(),
                    "InterfaceId HashMap key inconsistency"
                );

                if &interface != existing_interface {
                    *existing_interface = interface;
                    log::warn!(target: "underlay_observer::information_base", "Preexisting interface with same index updated: {:?}", existing_interface.interface_id());
                }
                false
            }
            Entry::Vacant(entry) => {
                entry.insert(InterfaceState::from(interface));
                true
            }
        }
    }

    pub fn get_available(&self) -> impl Iterator<Item = &InterfaceId> {
        self.interfaces.keys()
    }
}

#[cfg(test)]
mod test {

    use std::net::Ipv6Addr;

    use super::*;
    use crate::domain::underlay::EthAddr;

    const LL_IPV6: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    const MAC: EthAddr = [0x00, 0x00, 0x5E, 0x00, 0x53, 0x00];
    const BROADCAST_MAC: EthAddr = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff];

    fn sample_interface() -> (InterfaceId, Interface) {
        let interface_id = InterfaceId::try_from(42).unwrap();
        let interface = Interface::new(interface_id, MAC, BROADCAST_MAC);

        (interface_id, interface)
    }

    #[test]
    fn empty_default() {
        let ulnib = UnderlayInformationBase::default();
        assert!(
            ulnib.get_available().next().is_none(),
            "no available interfaces"
        );

        let UnderlayInformationBase {
            neighbors,
            neighbor_ids,
            interfaces,
            ..
        } = ulnib;
        assert!(neighbors.is_empty(), "no neighbors");
        assert!(neighbor_ids.is_empty(), "no ids");
        assert!(interfaces.is_empty(), "no interfaces");
    }

    fn neighbor(n: u128) -> UnderlayNeighbor {
        let (interface_id, _) = sample_interface();
        UnderlayNeighbor::new(Ipv6Addr::from_bits(LL_IPV6.to_bits() + n), interface_id)
    }

    fn set_next_cid(ulnib: &mut UnderlayInformationBase, cid: u32) {
        let (interface_id, _) = sample_interface();
        ulnib
            .interfaces
            .get_mut(&interface_id)
            .expect("should be state associated with upped interface")
            .next_cid = ConnectionId(cid);
    }

    #[test]
    fn avoid_ulnid_collision() {
        let mut ulnib = UnderlayInformationBase::default();
        let (_, interface) = sample_interface();
        assert!(ulnib.interface_up(interface), "interface wasn't up");

        let first = ulnib
            .register_neighbor(neighbor(0), Instant::now())
            .unwrap();
        // the ids wrapped around to the one of the first neighbor
        set_next_cid(&mut ulnib, first.connection_id.0);
        let second = ulnib
            .register_neighbor(neighbor(1), Instant::now())
            .unwrap();

        assert_ne!(first, second);
        assert!(ulnib.get_information(&first).is_some());
        assert!(ulnib.get_information(&second).is_some());
    }

    #[test]
    fn connection_ids_wrap_around() {
        let mut ulnib = UnderlayInformationBase::default();
        let (_, interface) = sample_interface();
        assert!(ulnib.interface_up(interface), "interface wasn't up");
        set_next_cid(&mut ulnib, u32::MAX);

        let last = ulnib
            .register_neighbor(neighbor(0), Instant::now())
            .unwrap();
        let wrapped = ulnib
            .register_neighbor(neighbor(1), Instant::now())
            .unwrap();
        assert_eq!(last.connection_id, ConnectionId(u32::MAX));
        assert_eq!(wrapped.connection_id, ConnectionId(0));
    }

    #[test]
    fn neighbors_not_heard_from_expire() {
        let mut ulnib = UnderlayInformationBase::default();
        let (interface_id, interface) = sample_interface();
        ulnib.interface_up(interface);
        let timeout = Duration::from_secs(10);
        let t0 = Instant::now();
        let quiet = ulnib.register_neighbor(neighbor(0), t0).unwrap();
        let talking = ulnib.register_neighbor(neighbor(1), t0).unwrap();

        // hearing from a neighbor again refreshes it
        let t1 = t0 + Duration::from_secs(8);
        assert_eq!(ulnib.register_neighbor(neighbor(1), t1), Ok(talking));
        assert!(ulnib.collect_neighbors(t0 + timeout, timeout).is_empty());

        assert_eq!(
            ulnib.collect_neighbors(t0 + Duration::from_secs(11), timeout),
            [quiet]
        );
        assert!(ulnib.get_information(&quiet).is_none());
        assert!(ulnib.get_information(&talking).is_some());
        assert_eq!(
            ulnib.collect_neighbors(t1 + Duration::from_secs(11), timeout),
            [talking]
        );

        // an expired neighbor is a new neighbor when heard from again
        let back = ulnib
            .register_neighbor(neighbor(0), t1 + Duration::from_secs(12))
            .unwrap();
        assert_eq!(back.interface_id, interface_id);
        assert!(ulnib.get_information(&back).is_some());
    }

    #[test]
    fn avoid_interface_down() {
        let mut ulnib = UnderlayInformationBase::default();

        let down_interface = InterfaceId::try_from(42).unwrap();
        assert_eq!(
            ulnib.register_neighbor(
                UnderlayNeighbor::new(LL_IPV6, down_interface),
                Instant::now()
            ),
            Err(UnderlayNeighborInterfaceDownError(down_interface)),
            "shouldn't successfully insert on interface not previously upped"
        );
    }

    #[test]
    fn correct_next_ulnid() {
        let mut ulnib = UnderlayInformationBase::default();

        // insert link with matching ID first
        let (interface_id, interface) = sample_interface();
        assert!(ulnib.interface_up(interface), "interface wasn't up");

        let next_cid = ConnectionId::from(42);

        ulnib
            .interfaces
            .get_mut(&interface_id)
            .expect("should be state associated with upped interface")
            .next_cid = next_cid;

        let expected_ulnid = UnderlayNeighborId {
            interface_id,
            connection_id: next_cid,
        };

        // set next id to live id
        let ulnid = ulnib
            .register_neighbor(UnderlayNeighbor::new(LL_IPV6, interface_id), Instant::now())
            .unwrap();
        assert_eq!(ulnid, expected_ulnid, "ulnid should be next ulnid");
    }

    #[test]
    fn interface_up_down_behaviour() {
        let mut ulnib = UnderlayInformationBase::default();
        let interface_id = InterfaceId::try_from(42).unwrap();
        let interface = Interface::new(interface_id, [0; 6], [0; 6]);

        assert!(
            ulnib.interface_down(&interface_id).is_none(),
            "interface does not exist prior"
        );

        // interface up
        assert!(
            ulnib.interface_up(interface.clone()),
            "fresh interface is always up"
        );
        assert!(
            !ulnib.interface_up(interface.clone()),
            "interface already existed and registered as up"
        );

        assert_eq!(
            ulnib.get_available().next(),
            Some(&interface_id),
            "interface should be available on up"
        );

        // interface down
        {
            let mut affected_neighbors = ulnib.interface_down(&interface_id).expect("exists prior");
            assert_eq!(affected_neighbors.next(), None, "no neighbor effected");
        }

        assert_eq!(
            ulnib.get_available().next(),
            None,
            "no interfaces available"
        );

        // interface up
        assert!(
            ulnib.interface_up(interface.clone()),
            "interface was previously down"
        );
        assert!(
            !ulnib.interface_up(interface.clone()),
            "interface already existed and registered as up"
        );

        assert_eq!(
            ulnib.get_available().next(),
            Some(&interface_id),
            "interface should be available on up"
        );
    }
}
