//! The guarantees of the protocol (docs/dht-proto.md, Sections 6.4 and 17) under loss,
//! delay, reordering, outages and churn.
//!
//! A [Model] records what the root accepted, revision by revision, as the data owners'
//! calls succeed. Two kinds of checks run against the stores of all nodes:
//!
//! * Safety, after every step ([Model::check_safety]): a unit held anywhere in a revision
//!   holds what the root accepted in that revision, so equal revisions never differ (the
//!   CRDT of Section 17.1 relies on it), and it lives no longer than the root granted (G2),
//!   give or take the longest delay of a datagram on the way (ADR-0003).
//!   An Array is one unit: a copy missing an element in the root's revision breaks this.
//! * Liveness, once the network is healed and settled: the root and its replicas hold the
//!   latest revision of every unit (Section 17.2), every node reads it (G4), nodes that are
//!   no replica hold nothing (Section 15), and once the owners stop, every copy expires
//!   (Section 17.4).
//!
//! Losses are confined to the replication traffic, Replicate, Sync, Pull and their
//! answers, and the root never fails while it replicates: what the root accepted must
//! never be lost then.

use super::*;
use crate::{
    store::StoredEntry,
    units::Elements,
};

/// Lifetime the owners request: longer than a run.
const LIFETIME: Duration = Duration::from_secs(3600);

/// Selector of a unit: empty for Single and Array entries, the identifier of a pair.
type UnitId = String;

const WHOLE: &str = "";

/// A unit as a node holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct View {
    token: Token,
    revision: u64,
    deadline: Instant,
    /// Elements by index; a Single value or a pair at index 0. [`None`] for a tombstone.
    value: Option<Elements>,
}

/// The live units of `key` at the node `id`.
fn units_at(sim: &Sim, id: u128, key: u128) -> BTreeMap<UnitId, View> {
    let Some(dht) = sim.nodes.get(&address(id)) else {
        return BTreeMap::new();
    };
    let Some(entry) = dht.store.get(&NodeId::from(key), sim.now) else {
        return BTreeMap::new();
    };
    let view = |meta: &crate::store::Metadata, value: Option<Elements>| View {
        token: meta.token,
        revision: meta.revision,
        deadline: meta.deadline,
        value,
    };
    let at_zero = |value: &Vec<u8>| Elements::from([(0, value.clone())]);
    match entry {
        StoredEntry::Single(unit) => BTreeMap::from([(
            WHOLE.to_string(),
            view(&unit.meta, unit.value.as_ref().map(at_zero)),
        )]),
        StoredEntry::Array(unit) => {
            BTreeMap::from([(WHOLE.to_string(), view(&unit.meta, unit.value.clone()))])
        }
        StoredEntry::Dictionary(pairs) => pairs
            .iter()
            .filter(|(_, unit)| unit.meta.is_live(sim.now))
            .map(|(id, unit)| {
                (
                    id.clone(),
                    view(&unit.meta, unit.value.as_ref().map(at_zero)),
                )
            })
            .collect(),
    }
}

/// The token of the owner `id` for `key`.
fn token(id: u128, key: u128) -> Token {
    secret(id).token(&NodeId::from(key))
}

/// What the root accepted of a unit.
#[derive(Debug)]
struct UnitModel {
    owner: u128,
    /// The state of each accepted revision.
    history: BTreeMap<u64, Option<Elements>>,
    /// The latest deadline the root granted.
    deadline: Instant,
}

impl UnitModel {
    fn latest(&self) -> (u64, &Option<Elements>) {
        let (revision, state) = self.history.last_key_value().expect("accepted once");
        (*revision, state)
    }
}

/// What the roots accepted of the entry `key`.
#[derive(Debug)]
struct Model {
    key: u128,
    units: BTreeMap<UnitId, UnitModel>,
}

impl Model {
    fn new(key: u128) -> Self {
        Self {
            key,
            units: BTreeMap::new(),
        }
    }

    /// The latest state of `unit`, [`None`] if never written or a tombstone.
    fn state(&self, unit: &str) -> Option<&Elements> {
        self.units
            .get(unit)
            .and_then(|model| model.latest().1.as_ref())
    }

    /// The latest deadline the root granted to any unit.
    fn deadline(&self) -> Instant {
        self.units
            .values()
            .map(|unit| unit.deadline)
            .max()
            .expect("accepted once")
    }

    /// Records that the root accepted `state` as `revision` of `unit`, granting it to
    /// live until `deadline`.
    fn record(
        &mut self,
        owner: u128,
        unit: &str,
        revision: u64,
        state: Option<Elements>,
        deadline: Instant,
    ) {
        let model = self.units.entry(unit.to_string()).or_insert(UnitModel {
            owner,
            history: BTreeMap::new(),
            deadline,
        });
        model.deadline = model.deadline.max(deadline);
        assert_eq!(model.owner, owner, "unit {unit:?} changed its owner");
        if let Some(earlier) = model.history.get(&revision) {
            assert_eq!(
                earlier, &state,
                "revision {revision} of {unit:?} accepted with other values"
            );
        }
        model.history.insert(revision, state);
    }

    /// The `owner`'s call on `unit` succeeded with the lifetime `granted`, leaving `state`
    /// at the root `root`, which must hold exactly that.
    fn accepted(
        &mut self,
        sim: &Sim,
        root: u128,
        owner: u128,
        unit: &str,
        state: Option<Elements>,
        granted: Duration,
    ) {
        let view = units_at(sim, root, self.key)
            .remove(unit)
            .unwrap_or_else(|| panic!("the root {root} lacks the unit {unit:?} it accepted"));
        assert_eq!(
            view.token,
            token(owner, self.key),
            "the root holds another owner"
        );
        assert_eq!(
            view.value, state,
            "the root {root} holds other values than the owner wrote, revision {}",
            view.revision
        );
        self.record(owner, unit, view.revision, state, sim.now + granted);
    }

    /// The `owner`'s calls on the whole Array or Single entry succeeded in this order,
    /// leaving `states`, each with its granted lifetime: one revision after another, as a
    /// single owner's revisions of one unit follow each other at the root.
    fn accepted_in_order(
        &mut self,
        sim: &Sim,
        root: u128,
        owner: u128,
        states: Vec<(Option<Elements>, Duration)>,
    ) {
        let view = units_at(sim, root, self.key)
            .remove(WHOLE)
            .unwrap_or_else(|| panic!("the root {root} lacks the entry it accepted"));
        let (last, _) = states.last().expect("at least one call");
        assert_eq!(
            &view.value, last,
            "the root {root} holds other values than the owner wrote, revision {}",
            view.revision
        );
        let first = view.revision + 1 - states.len() as u64;
        for (revision, (state, granted)) in (first..).zip(states) {
            self.record(owner, WHOLE, revision, state, sim.now + granted);
        }
    }

    /// Safety: every copy at `nodes` holds what the root accepted in its revision, and
    /// lives no longer than the root granted.
    fn check_safety(&self, sim: &Sim, nodes: impl IntoIterator<Item = u128>) {
        for id in nodes {
            for (unit, view) in units_at(sim, id, self.key) {
                let model = self
                    .units
                    .get(&unit)
                    .unwrap_or_else(|| panic!("node {id} holds the unknown unit {unit:?}"));
                assert_eq!(
                    view.token,
                    token(model.owner, self.key),
                    "node {id}, {unit:?}"
                );
                let accepted = model.history.get(&view.revision).unwrap_or_else(|| {
                    panic!(
                        "node {id} holds revision {} of {unit:?}, which the root never accepted",
                        view.revision
                    )
                });
                assert_eq!(
                    &view.value, accepted,
                    "node {id} holds revision {} of {unit:?} with other values than the root accepted",
                    view.revision
                );
                assert!(
                    view.deadline <= model.deadline + sim.max_delay,
                    "node {id} keeps {unit:?} {:?} longer than the root granted",
                    view.deadline - model.deadline
                );
            }
        }
    }

    /// Liveness: `replicas` hold the latest revision of every unit, and nothing else.
    fn check_converged(&self, sim: &Sim, replicas: impl IntoIterator<Item = u128>) {
        let expected: BTreeMap<UnitId, (u64, Option<Elements>)> = self
            .units
            .iter()
            .map(|(unit, model)| {
                let (revision, state) = model.latest();
                (unit.clone(), (revision, state.clone()))
            })
            .collect();
        for id in replicas {
            let held: BTreeMap<UnitId, (u64, Option<Elements>)> = units_at(sim, id, self.key)
                .into_iter()
                .map(|(unit, view)| (unit, (view.revision, view.value)))
                .collect();
            assert_eq!(held, expected, "replica {id} hasn't converged");
        }
    }

    /// Liveness: a get at every node of `nodes` returns the latest values (G4, G5).
    fn check_reads(&self, sim: &mut Sim, nodes: impl IntoIterator<Item = u128>) {
        let mut expected: Vec<(Option<api::Selector>, Vec<u8>)> = Vec::new();
        for (unit, model) in &self.units {
            let Some(elements) = model.latest().1 else {
                continue;
            };
            for (index, value) in elements {
                let selector = match unit.as_str() {
                    // a Single value is at index 0, like its reads below
                    WHOLE => Some(api::Selector::Index(*index)),
                    id => Some(api::Selector::Identifier(id.to_string())),
                };
                expected.push((selector, value.clone()));
            }
        }
        expected.sort();
        for id in nodes {
            let read = sim.get(id, self.key, None);
            if expected.is_empty() {
                assert_eq!(
                    read,
                    Err(api::Error::NotFound),
                    "node {id} reads a deleted entry"
                );
                continue;
            }
            let entry = read.unwrap_or_else(|e| panic!("node {id} can't read the entry: {e:?}"));
            let mut elements: Vec<(Option<api::Selector>, Vec<u8>)> = entry
                .elements
                .into_iter()
                .map(|element| {
                    let selector = element.selector.or(Some(api::Selector::Index(0)));
                    (selector, element.value)
                })
                .collect();
            elements.sort();
            assert_eq!(elements, expected, "node {id} reads other values");
        }
    }
}

/// Every node of `nodes` holds nothing, not even dead units: the owners stopped and all
/// copies expired and were collected (Section 17.4).
fn check_expired(sim: &Sim, nodes: impl IntoIterator<Item = u128>) {
    for id in nodes {
        if let Some(dht) = sim.nodes.get(&address(id)) {
            assert_eq!(dht.store.len(), 0, "node {id} keeps expired entries");
            assert!(dht.holding.is_empty(), "node {id} keeps a holding state");
        }
    }
}

/// Runs the clock until every copy granted by the model expired and was collected.
fn run_until_expired(sim: &mut Sim, model: &Model, config: &Config) {
    // the collect runs every 0.5 to 1.5 collect intervals
    sim.run_until(model.deadline() + config.collect_interval * 2);
}

fn granted(response: Response) -> Duration {
    match response {
        Ok(Answer::Put(granted) | Answer::Delete(granted)) => granted,
        other => panic!("expected the call to succeed, got {other:?}"),
    }
}

fn put_element(key: u128, index: u32, value: &[u8]) -> Request {
    Request::Put(api::Put {
        key: NodeId::from(key),
        entry_type: EntryType::Array,
        selector: Some(api::Selector::Index(index)),
        value: value.to_vec(),
        lifetime: Some(LIFETIME),
        keep_alive: false,
    })
}

fn put_single(key: u128, value: &[u8]) -> Request {
    Request::Put(api::Put {
        key: NodeId::from(key),
        entry_type: EntryType::Single,
        selector: None,
        value: value.to_vec(),
        lifetime: Some(LIFETIME),
        keep_alive: false,
    })
}

fn put_pair(key: u128, id: &str, value: &[u8]) -> Request {
    Request::Put(api::Put {
        key: NodeId::from(key),
        entry_type: EntryType::Dictionary,
        selector: identifier(id),
        value: value.to_vec(),
        lifetime: Some(LIFETIME),
        keep_alive: false,
    })
}

fn delete(key: u128, entry_type: EntryType, selector: Option<api::Selector>) -> Request {
    Request::Delete(api::Delete {
        key: NodeId::from(key),
        entry_type,
        selector,
        lifetime: Some(LIFETIME),
        keep_alive: false,
    })
}

/// The state of an Array after writing `value` at `index`.
fn written(state: Option<&Elements>, index: u32, value: &[u8]) -> Option<Elements> {
    let mut elements = state.cloned().unwrap_or_default();
    elements.insert(index, value.to_vec());
    Some(elements)
}

/// The state of an Array after deleting `index`: deleting the last element deletes it.
fn removed(state: Option<&Elements>, index: u32) -> Option<Elements> {
    let mut elements = state.cloned().unwrap_or_default();
    elements.remove(&index);
    (!elements.is_empty()).then_some(elements)
}

/// The owner `owner` writes `value` at `index` of the Array [KEY] whose root is `root`.
fn write_element(
    sim: &mut Sim,
    model: &mut Model,
    root: u128,
    owner: u128,
    index: u32,
    value: &[u8],
) {
    let response = sim.call(owner, put_element(KEY, index, value));
    let state = written(model.state(WHOLE), index, value);
    model.accepted_in_order(sim, root, owner, vec![(state, granted(response))]);
}

/// Whether `message` replicates or syncs entries between holders.
fn is_replication(message: &rpc::Message) -> bool {
    matches!(
        &message.body,
        rpc::Body::Request(
            rpc::Request::Replicate(_) | rpc::Request::Sync(_) | rpc::Request::Pull(_)
        ) | rpc::Body::Response(rpc::Response::Pulled(_) | rpc::Response::SyncAck)
    )
}

fn is_replicate(message: &rpc::Message) -> bool {
    matches!(
        &message.body,
        rpc::Body::Request(rpc::Request::Replicate(_))
    )
}

/// The node at `address`, the inverse of [address].
fn id_of(address: &Ipv6Addr) -> u128 {
    address.to_bits() & 0xffff_ffff
}

/// Loses the Replicates to the node `id`.
fn lose_replicates_to(sim: &mut Sim, id: u128) {
    let lost = address(id);
    sim.fault = Some(Box::new(move |_, to, message| {
        if to == lost && is_replicate(message) {
            Fate::Drop
        } else {
            Fate::Deliver
        }
    }));
}

/// Crashes the node `id`: kirad of every other node invalidates it.
fn crash(sim: &mut Sim, id: u128) {
    sim.nodes.remove(&address(id));
    let others: Vec<u128> = sim.nodes.keys().map(id_of).collect();
    for other in others {
        sim.event(
            other,
            KiraEvent::Contact(ContactEvent::Invalid(Contact {
                valid: false,
                ..contact(id)
            })),
        );
    }
}

/// Starts the node `id` and lets it and the running nodes meet.
fn join(sim: &mut Sim, id: u128, config: &Config) {
    let others: Vec<u128> = sim.nodes.keys().map(id_of).collect();
    sim.spawn(id, config);
    sim.knows(id, &others);
    for other in others {
        sim.knows(other, &[id]);
    }
}

/// Replication of the root: k = 3, the nodes 1 to 8, the root of [KEY] is 1.
fn eight(sim: &mut Sim) -> Config {
    let config = config3();
    sim.mesh(&NODES, &config);
    config
}

const NODES: [u128; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

/// The root of [KEY] and the nodes that may become unreachable in [eight].
const HOLDERS: [u128; 4] = [1, 2, 3, 4];

/// The nodes that keep `key` durably: its root, and those of the root's k closest contacts
/// to the key that are replicas by their own view.
///
/// The root replicates to its k closest contacts to the key (Section 11), but a node is a
/// replica only if the closest node to the key is among its own k closest contacts
/// (Section 2). In [eight], 4 is among the root's but drains what it receives, and 8 is a
/// replica by its own view but receives nothing.
fn replicas(sim: &Sim, key: u128) -> Vec<u128> {
    let key = NodeId::from(key);
    let (root, dht) = sim
        .nodes
        .iter()
        .find(|(_, dht)| dht.overlay.is_root(&key))
        .expect("a root");
    let mut holders = vec![id_of(root)];
    for contact in dht.overlay.other_replicas(&key, dht.config.redundancy) {
        let replica = &sim.nodes[&contact.address];
        if replica.overlay.is_replica(&key, replica.config.redundancy) {
            holders.push(id_of(&contact.address));
        }
    }
    holders
}

// ---------------------------------------------------------------------------
// Arrays: one owner, one unit, elements written one by one
// ---------------------------------------------------------------------------

/// A replica that missed the Replicate of an element must not take the element of a
/// later one on top of its older revision: it would hold the root's revision without the
/// missed element, which no digest reveals, as the revisions are equal.
#[test]
fn replica_that_missed_an_element_never_holds_the_root_revision_without_it() {
    let mut sim = Sim::new();
    let config = eight(&mut sim);
    let mut model = Model::new(KEY);
    let owner = 8;

    write_element(&mut sim, &mut model, 1, owner, 0, b"a");
    lose_replicates_to(&mut sim, 2);
    write_element(&mut sim, &mut model, 1, owner, 1, b"b");
    sim.fault = None;
    write_element(&mut sim, &mut model, 1, owner, 2, b"c");
    model.check_safety(&sim, NODES);

    sim.advance(config.restore_interval * 3);
    model.check_safety(&sim, NODES);
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, NODES);
}

/// A replica without the Array must not create it from the element of a Replicate: the
/// root holds more elements.
#[test]
fn replica_without_the_array_never_holds_a_part_of_it() {
    let mut sim = Sim::new();
    let config = eight(&mut sim);
    let mut model = Model::new(KEY);
    let owner = 8;

    lose_replicates_to(&mut sim, 2);
    write_element(&mut sim, &mut model, 1, owner, 0, b"a");
    sim.fault = None;
    write_element(&mut sim, &mut model, 1, owner, 1, b"b");
    model.check_safety(&sim, NODES);
    // the replica answers reads in its revision, so it must hold all of it
    model.check_reads(&mut sim, [2]);

    sim.advance(config.restore_interval * 3);
    model.check_converged(&sim, replicas(&sim, KEY));
}

/// The deletion of an element reaches a replica that missed the element's write.
#[test]
fn element_deletion_on_a_replica_that_missed_the_write() {
    let mut sim = Sim::new();
    let config = eight(&mut sim);
    let mut model = Model::new(KEY);
    let owner = 8;

    write_element(&mut sim, &mut model, 1, owner, 0, b"a");
    lose_replicates_to(&mut sim, 3);
    write_element(&mut sim, &mut model, 1, owner, 1, b"b");
    write_element(&mut sim, &mut model, 1, owner, 2, b"c");
    sim.fault = None;
    let response = sim.call(
        owner,
        delete(KEY, EntryType::Array, Some(api::Selector::Index(0))),
    );
    let state = removed(model.state(WHOLE), 0);
    model.accepted_in_order(&sim, 1, owner, vec![(state, granted(response))]);
    model.check_safety(&sim, NODES);

    sim.advance(config.restore_interval * 3);
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, NODES);
}

/// A Replicate that arrives after a newer one, e.g. delayed on the way, doesn't take a
/// replica back to an older revision of a Single entry.
#[test]
fn late_replicate_doesnt_take_a_replica_back() {
    let mut sim = Sim::new();
    eight(&mut sim);
    let mut model = Model::new(KEY);
    let owner = 8;

    let late = address(2);
    sim.fault = Some(Box::new(move |_, to, message| {
        if to == late && is_replicate(message) {
            Fate::Hold
        } else {
            Fate::Deliver
        }
    }));
    let response = sim.call(owner, put_single(KEY, b"1"));
    model.accepted_in_order(
        &sim,
        1,
        owner,
        vec![(
            Some(Elements::from([(0, b"1".to_vec())])),
            granted(response),
        )],
    );
    sim.fault = None;
    let response = sim.call(owner, put_single(KEY, b"2"));
    model.accepted_in_order(
        &sim,
        1,
        owner,
        vec![(
            Some(Elements::from([(0, b"2".to_vec())])),
            granted(response),
        )],
    );
    sim.release();

    model.check_safety(&sim, NODES);
    // until the next re-replication, the replica would answer reads with the old value
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, NODES);
}

/// A Replicate of an element that arrives after a newer one doesn't take a replica back.
#[test]
fn late_element_replicate_doesnt_take_a_replica_back() {
    let mut sim = Sim::new();
    eight(&mut sim);
    let mut model = Model::new(KEY);
    let owner = 8;

    write_element(&mut sim, &mut model, 1, owner, 0, b"a");
    let late = address(2);
    sim.fault = Some(Box::new(move |_, to, message| {
        if to == late && is_replicate(message) {
            Fate::Hold
        } else {
            Fate::Deliver
        }
    }));
    write_element(&mut sim, &mut model, 1, owner, 1, b"b");
    sim.fault = None;
    write_element(&mut sim, &mut model, 1, owner, 2, b"c");
    sim.release();

    model.check_safety(&sim, NODES);
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, NODES);
}

/// A new root that wasn't seeded yet holds none of the Array when the owner writes an
/// element: it must not answer with an Array of that element only, which its replicas,
/// holding the rest, would never repair.
#[test]
fn new_root_never_creates_a_part_of_an_array() {
    let mut sim = Sim::new();
    let config = config3();
    let nodes = [2, 3, 4, 5, 6, 7, 8];
    sim.mesh(&nodes, &config);
    let mut model = Model::new(KEY);
    let owner = 8;
    for (index, value) in [b"a", b"b", b"c"].into_iter().enumerate() {
        write_element(&mut sim, &mut model, 2, owner, index as u32, value);
    }

    // 1 is closer to the key: the root 2 seeds it after the churn delay
    join(&mut sim, 1, &config);
    write_element(&mut sim, &mut model, 1, owner, 3, b"d");
    model.check_safety(&sim, NODES);

    sim.advance(config.restore_interval * 3);
    model.check_safety(&sim, NODES);
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, NODES);
}

/// The root fails after a Replicate reached some replicas only: the closest replica,
/// the new root, lacks the latest revision, which another replica holds. An element
/// written next must not lose the element of the missed revision.
#[test]
fn new_root_behind_a_replica_keeps_every_element() {
    let mut sim = Sim::new();
    let config = eight(&mut sim);
    let mut model = Model::new(KEY);
    let owner = 8;

    write_element(&mut sim, &mut model, 1, owner, 0, b"a");
    lose_replicates_to(&mut sim, 2);
    write_element(&mut sim, &mut model, 1, owner, 1, b"b");
    sim.fault = None;
    crash(&mut sim, 1);

    write_element(&mut sim, &mut model, 2, owner, 2, b"c");
    model.check_safety(&sim, NODES);

    sim.advance(config.restore_interval * 3);
    model.check_safety(&sim, NODES);
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, [2, 3, 4, 5, 6, 7, 8]);
}

/// k = 3 replicas tolerate two crashes long after the replication: here the root and the
/// only replica that kept the entry.
///
/// The root replicates to its k closest contacts to the key, 3, 4 and 5 (Section 11), but
/// 4 and 5 are no replicas by their own view: the root isn't among their 3 closest
/// contacts (Section 2). They drain what they receive back to the root and delete it, so
/// the root and 3 hold the only copies.
#[test]
#[ignore = "Sections 2 and 11 disagree on the replicas: copies get dropped"]
fn crashes_after_replication_lose_nothing() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[1, 3, 4, 5, 6, 7, 8], &config);
    let mut model = Model::new(KEY);
    let owner = 8;
    for (index, value) in [b"a", b"b", b"c"].into_iter().enumerate() {
        write_element(&mut sim, &mut model, 1, owner, index as u32, value);
    }
    sim.advance(config.restore_interval * 2);

    crash(&mut sim, 3);
    sim.advance(config.restore_interval * 2);
    crash(&mut sim, 1);
    sim.advance(config.restore_interval * 2);
    model.check_reads(&mut sim, [4, 5, 6, 7, 8]);
}

/// Every element kept alive is stored again when the root lost the Array, not only the
/// first one refreshed.
#[test]
fn every_kept_alive_element_is_stored_again() {
    let mut sim = Sim::new();
    eight(&mut sim);
    let owner = 8;
    for (index, value) in [b"a", b"b", b"c"].into_iter().enumerate() {
        let request = Request::Put(api::Put {
            key: NodeId::from(KEY),
            entry_type: EntryType::Array,
            selector: Some(api::Selector::Index(index as u32)),
            value: value.to_vec(),
            lifetime: Some(Duration::from_secs(600)),
            keep_alive: true,
        });
        granted(sim.call(owner, request));
    }
    // every holder loses the Array, e.g. after a partition outlived it
    for dht in sim.nodes.values_mut() {
        dht.store.remove(&NodeId::from(KEY));
    }

    sim.advance(Duration::from_secs(1200));
    let values: Vec<Vec<u8>> = sim.values(1, KEY).unwrap();
    assert_eq!(values, vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
}

/// The owner keeps an element alive although it missed the response to a later write the
/// root accepted: its refresh carries an older revision than the root's.
#[test]
fn keep_alive_survives_a_lost_response() {
    let mut sim = Sim::new();
    eight(&mut sim);
    let owner = 8;
    let lifetime = Duration::from_secs(600);
    let put = |value: &[u8]| {
        Request::Put(api::Put {
            key: NodeId::from(KEY),
            entry_type: EntryType::Single,
            selector: None,
            value: value.to_vec(),
            lifetime: Some(lifetime),
            keep_alive: true,
        })
    };
    granted(sim.call(owner, put(b"a")));

    let owner_address = address(owner);
    sim.fault = Some(Box::new(move |_, to, message| {
        let published = matches!(
            message.body,
            rpc::Body::Response(rpc::Response::Published(_))
        );
        if to == owner_address && published {
            Fate::Drop
        } else {
            Fate::Deliver
        }
    }));
    assert_eq!(sim.call(owner, put(b"b")), Err(api::Error::Timeout));
    sim.fault = None;

    sim.advance(lifetime * 3);
    assert_eq!(sim.values(1, KEY), Ok(vec![b"b".to_vec()]));
}

// ---------------------------------------------------------------------------
// Randomized runs
// ---------------------------------------------------------------------------

/// What goes wrong during a randomized run.
#[derive(Debug, Clone, Copy, Default)]
struct Chaos {
    /// Probability that a replication datagram is lost.
    loss: f64,
    /// Probability that a replication datagram is held back, delivered after later ones.
    delay: f64,
    /// Whether the datagrams in flight are delivered in random order.
    shuffle: bool,
    /// Whether replicas become unreachable for a while.
    outages: bool,
}

const STEPS: usize = 60;

/// Seeds of each randomized run: `DHT_SEEDS`, 24 by default; e.g.
/// `DHT_SEEDS=400 cargo test --release -p kira-dht-core invariants` for a longer search.
fn seeds() -> std::ops::Range<u64> {
    let seeds = std::env::var("DHT_SEEDS")
        .ok()
        .and_then(|seeds| seeds.parse().ok())
        .unwrap_or(24);
    0..seeds
}

/// Loses and holds back replication datagrams as `chaos` says.
fn inject(sim: &mut Sim, chaos: Chaos, seed: u64) {
    let mut rng = StdRng::seed_from_u64(seed ^ 0xfa17);
    sim.fault = Some(Box::new(move |_, _, message| {
        if !is_replication(message) {
            Fate::Deliver
        } else if rng.random_bool(chaos.loss) {
            Fate::Drop
        } else if rng.random_bool(chaos.delay) {
            Fate::Hold
        } else {
            Fate::Deliver
        }
    }));
    if chaos.shuffle {
        sim.shuffle = Some(StdRng::seed_from_u64(seed));
    }
}

/// Heals the network: no losses, delays and outages anymore; held datagrams arrive.
fn heal(sim: &mut Sim) {
    sim.fault = None;
    sim.shuffle = None;
    sim.down.clear();
    sim.release();
}

/// An owner writes and deletes the elements of an Array, a few calls at a time, while
/// replication suffers from `chaos`.
fn array_run(seed: u64, chaos: Chaos) {
    let mut sim = Sim::new();
    let config = eight(&mut sim);
    let mut rng = StdRng::seed_from_u64(seed);
    let mut model = Model::new(KEY);
    let owner = 8;
    inject(&mut sim, chaos, seed);

    for step in 0..STEPS {
        if chaos.outages && rng.random_bool(0.3) {
            let replica = HOLDERS[rng.random_range(1..HOLDERS.len())];
            let down = !sim.down.contains(&address(replica));
            sim.set_down(replica, down);
        }
        if rng.random_bool(0.2) {
            sim.release();
        }
        // a few calls at once: the owner runs them one after another
        let mut state = model.state(WHOLE).cloned();
        let mut calls = Vec::new();
        for call in 0..rng.random_range(1..=3) {
            let elements = state
                .as_ref()
                .map(|e| e.keys().copied().collect::<Vec<_>>());
            let (request, next) = match elements {
                Some(_) if rng.random_bool(0.05) => (delete(KEY, EntryType::Array, None), None),
                Some(indices) if rng.random_bool(0.3) => {
                    let index = indices[rng.random_range(0..indices.len())];
                    let request = delete(KEY, EntryType::Array, Some(api::Selector::Index(index)));
                    (request, removed(state.as_ref(), index))
                }
                _ => {
                    let index = rng.random_range(0..8);
                    let value = format!("{step}.{call}").into_bytes();
                    let next = written(state.as_ref(), index, &value);
                    (put_element(KEY, index, &value), next)
                }
            };
            calls.push((sim.submit(owner, request), next.clone()));
            state = next;
        }
        let states = calls
            .into_iter()
            .map(|(request, state)| (state, granted(sim.response(request))))
            .collect();
        model.accepted_in_order(&sim, 1, owner, states);
        model.check_safety(&sim, NODES);

        sim.advance(Duration::from_millis(rng.random_range(0..30_000)));
        model.check_safety(&sim, NODES);
    }

    heal(&mut sim);
    sim.advance(config.restore_interval * 3);
    model.check_safety(&sim, NODES);
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, NODES);

    run_until_expired(&mut sim, &model, &config);
    check_expired(&sim, NODES);
}

#[test]
fn arrays_converge_despite_losses() {
    for seed in seeds() {
        array_run(
            seed,
            Chaos {
                loss: 0.3,
                ..Chaos::default()
            },
        );
    }
}

#[test]
fn arrays_converge_despite_delays_and_reordering() {
    for seed in seeds() {
        array_run(
            seed,
            Chaos {
                loss: 0.1,
                delay: 0.2,
                shuffle: true,
                ..Chaos::default()
            },
        );
    }
}

#[test]
fn arrays_converge_despite_replica_outages() {
    for seed in seeds() {
        array_run(
            seed,
            Chaos {
                loss: 0.1,
                outages: true,
                ..Chaos::default()
            },
        );
    }
}

/// Two owners write and delete pairs of one Dictionary while replication suffers from
/// `chaos`; neither can change the other's pairs (G1).
fn dictionary_run(seed: u64, chaos: Chaos) {
    let mut sim = Sim::new();
    let config = eight(&mut sim);
    let mut rng = StdRng::seed_from_u64(seed);
    let mut model = Model::new(KEY);
    let owners: [(u128, [&str; 3]); 2] = [(7, ["a", "b", "c"]), (8, ["d", "e", "f"])];
    inject(&mut sim, chaos, seed);

    for step in 0..STEPS {
        if chaos.outages && rng.random_bool(0.3) {
            let replica = HOLDERS[rng.random_range(1..HOLDERS.len())];
            let down = !sim.down.contains(&address(replica));
            sim.set_down(replica, down);
        }
        if rng.random_bool(0.2) {
            sim.release();
        }
        let (owner, pairs) = owners[rng.random_range(0..owners.len())];
        let (_, others) = owners
            .iter()
            .find(|(other, _)| *other != owner)
            .expect("two");
        let foreign = others[rng.random_range(0..others.len())];
        if model.units.contains_key(foreign) && rng.random_bool(0.1) {
            // G1: the other owner's pair is reserved until it expires
            let response = sim.call(owner, put_pair(KEY, foreign, b"stolen"));
            assert_eq!(response, Err(api::Error::PermissionDenied));
        } else {
            let pair = pairs[rng.random_range(0..pairs.len())];
            let (request, state) = if rng.random_bool(0.3) {
                (delete(KEY, EntryType::Dictionary, identifier(pair)), None)
            } else {
                let value = format!("{step}").into_bytes();
                let state = Some(Elements::from([(0, value.clone())]));
                (put_pair(KEY, pair, &value), state)
            };
            let response = sim.call(owner, request);
            model.accepted(&sim, 1, owner, pair, state, granted(response));
        }
        model.check_safety(&sim, NODES);

        sim.advance(Duration::from_millis(rng.random_range(0..30_000)));
        model.check_safety(&sim, NODES);
    }

    heal(&mut sim);
    sim.advance(config.restore_interval * 3);
    model.check_safety(&sim, NODES);
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, NODES);

    run_until_expired(&mut sim, &model, &config);
    check_expired(&sim, NODES);
}

#[test]
fn dictionaries_converge_despite_losses_and_reordering() {
    for seed in seeds() {
        dictionary_run(
            seed,
            Chaos {
                loss: 0.2,
                delay: 0.1,
                shuffle: true,
                outages: true,
            },
        );
    }
}

/// An owner writes the elements of an Array while nodes join, also closer to the key,
/// and crash, also the root. With `loss`, replication datagrams get lost, but the network
/// heals and settles before a node crashes: a root that crashes before its writes reached
/// any replica loses them, which no protocol can prevent.
fn churn_run(seed: u64, loss: f64) {
    let mut sim = Sim::new();
    let config = config3();
    let mut rng = StdRng::seed_from_u64(seed);
    let mut alive: BTreeSet<u128> = (3..=10).collect();
    sim.mesh(&alive.iter().copied().collect::<Vec<_>>(), &config);
    let mut joining: Vec<u128> = vec![1, 2, 11, 12, 13];
    let mut crashes = 0;
    let mut model = Model::new(KEY);
    let owner = 10;
    let all = || 1..=13;
    let chaos = Chaos {
        loss,
        ..Chaos::default()
    };
    inject(&mut sim, chaos, seed);

    for step in 0..STEPS {
        match rng.random_range(0..10) {
            0 | 1 if !joining.is_empty() => {
                let id = joining.remove(rng.random_range(0..joining.len()));
                join(&mut sim, id, &config);
                alive.insert(id);
            }
            2 if crashes < config.redundancy - 1 => {
                heal(&mut sim);
                sim.advance(config.restore_interval * 2);
                model.check_safety(&sim, all());
                // never one of the last two durable copies: see
                // `crashes_after_replication_lose_nothing`
                let durable = replicas(&sim, KEY);
                let candidates: Vec<u128> = alive
                    .iter()
                    .copied()
                    .filter(|id| *id != owner)
                    .filter(|id| durable.len() > 2 || !durable.contains(id))
                    .collect();
                let id = candidates[rng.random_range(0..candidates.len())];
                crash(&mut sim, id);
                inject(&mut sim, chaos, seed + step as u64);
                alive.remove(&id);
                crashes += 1;
            }
            _ => {}
        }
        let root = *alive.first().expect("nodes left");
        let index = rng.random_range(0..8);
        let value = format!("{step}").into_bytes();
        let response = sim.call(owner, put_element(KEY, index, &value));
        let state = written(model.state(WHOLE), index, &value);
        model.accepted_in_order(&sim, root, owner, vec![(state, granted(response))]);
        model.check_safety(&sim, all());

        // sometimes before the seeding of a new contact, sometimes after
        sim.advance(Duration::from_millis(rng.random_range(0..10_000)));
        model.check_safety(&sim, all());
    }

    heal(&mut sim);
    sim.advance(config.restore_interval * 3);
    model.check_safety(&sim, all());
    model.check_converged(&sim, replicas(&sim, KEY));
    model.check_reads(&mut sim, alive.iter().copied());
    // replicas by their own view that hold a copy are up to date, and so are nodes that are
    // no replica: they drain what they hold, e.g. as the root keeps syncing it to them
    for id in alive.iter().copied() {
        if !units_at(&sim, id, KEY).is_empty() {
            model.check_converged(&sim, [id]);
        }
    }

    run_until_expired(&mut sim, &model, &config);
    check_expired(&sim, all());
}

#[test]
fn arrays_converge_despite_churn() {
    for seed in seeds() {
        churn_run(seed, 0.0);
    }
}

#[test]
fn arrays_converge_despite_churn_and_losses() {
    for seed in seeds() {
        churn_run(seed, 0.2);
    }
}
