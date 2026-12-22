//! Clusters of DHT cores in a deterministic simulation: an in-memory network delivering
//! datagrams in order and without delay, and a virtual clock.
//!
//! A [Sim] hands each call to a node and settles: it delivers the datagrams in flight
//! until none is left. Advancing the clock jumps to the next timeout of any node. Nodes
//! that are down drop the datagrams sent to them, which is how the tests lose datagrams.
//! A raw client at `::ff` sends handcrafted RPCs for the tests of the protocol, and the
//! Sim counts the datagrams each node sends. A [Fault] decides the fate of single
//! datagrams, and a shuffle delivers those in flight in random order.
//!
//! `invariants` checks the guarantees of the protocol under loss, reordering and churn.

use std::{
    collections::{
        BTreeMap,
        BTreeSet,
        VecDeque,
    },
    net::Ipv6Addr,
    time::{
        Duration,
        Instant,
    },
};

use kira_r2kad::domain::{
    NodeId,
    bucket::DEFAULT_BUCKET_SIZE,
};
use rand::rngs::StdRng;

use super::{
    acked_sync::SyncReason,
    sync::{
        chunks,
        unit_size,
    },
    *,
};
use crate::{
    api::{
        self,
        Answer,
    },
    entry::EntryType,
    overlay::Contact,
    rpc::{
        Bytes,
        FetchMode,
        List,
        Millis,
        PublishRsp,
        SyncContent,
        SyncReq,
        WireDigest,
        WireEntryType,
        WireOption,
        WirePublishMode,
        WireSelector,
        WireUnit,
        WireUnitValue,
    },
    token::Token,
};

/// Prefix of the KeyIPs of nodes with key-based routing.
const KEY_IP_PREFIX: kira_r2kad::domain::Ipv6Prefix16 = kira_r2kad::domain::DEFAULT_KEY_IP_PREFIX;

/// The address of the node `id`.
fn address(id: u128) -> Ipv6Addr {
    Ipv6Addr::from_bits(0xfc00 << 112 | id)
}

fn contact(id: u128) -> Contact {
    Contact {
        id: NodeId::from(id),
        address: address(id),
        valid: true,
    }
}

/// The secret of the node `id`, unless given.
fn secret(id: u128) -> Secret {
    Secret::from([id as u8; crate::token::SIZE])
}

mod invariants;

/// What becomes of a datagram on the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Deliver,
    /// Lost.
    Drop,
    /// Kept back until [Sim::release].
    Hold,
}

/// Decides the [Fate] of a datagram from, to, by its message.
type Fault = Box<dyn FnMut(Ipv6Addr, Ipv6Addr, &rpc::Message) -> Fate>;

/// Upper bound of datagrams delivered by one [Sim::settle], against endless ping-pong.
const MAX_DELIVERIES: usize = 100_000;

/// Upper bound of the virtual time a call may take.
const MAX_CALL_TIME: Duration = Duration::from_secs(3600);

/// DHT cores on an in-memory network with a virtual clock.
///
/// Also a client injecting raw requests into the network ([Sim::rpc]).
struct Sim {
    now: Instant,
    nodes: BTreeMap<Ipv6Addr, Dht>,
    /// Addresses whose datagrams get lost.
    down: BTreeSet<Ipv6Addr>,
    /// Datagrams sent per address, including lost ones.
    sent: BTreeMap<Ipv6Addr, usize>,
    /// Datagrams on the way: to, datagram.
    in_flight: VecDeque<(Ipv6Addr, Vec<u8>)>,
    /// Answers of the cores to [Sim::submit].
    responses: BTreeMap<RequestId, Response>,
    next_request: u64,
    /// Responses to the client by nonce.
    client: BTreeMap<u64, rpc::Response>,
    next_nonce: u64,
    /// Whether nodes spawned from now on support key-based routing: datagrams to a KeyIP
    /// are delivered to the running node closest to the key.
    key_routing: bool,
    /// The bucket size kirad reports to the nodes spawned next.
    bucket_size: usize,
    /// The node KeyIPs are delivered to instead of the closest one, e.g. while kirad's view
    /// lags behind.
    key_owner: Option<Ipv6Addr>,
    /// Decides the fate of every datagram sent while set.
    fault: Option<Fault>,
    /// Datagrams kept back by the fault: since, to, datagram.
    held: Vec<(Instant, Ipv6Addr, Vec<u8>)>,
    /// The longest time a datagram was kept back: the receiver's deadlines are that much
    /// later than the sender's (ADR-0003).
    max_delay: Duration,
    /// Delivers the datagrams in flight in random order while set.
    shuffle: Option<StdRng>,
}

impl Sim {
    const CLIENT: u128 = 0xff;

    fn new() -> Self {
        Self {
            now: Instant::now(),
            nodes: BTreeMap::new(),
            down: BTreeSet::new(),
            sent: BTreeMap::new(),
            in_flight: VecDeque::new(),
            responses: BTreeMap::new(),
            next_request: 0,
            client: BTreeMap::new(),
            next_nonce: 0,
            key_routing: false,
            bucket_size: DEFAULT_BUCKET_SIZE,
            key_owner: None,
            fault: None,
            held: Vec::new(),
            max_delay: Duration::ZERO,
            shuffle: None,
        }
    }

    /// Starts the core `id`, replacing a running one (a restart).
    ///
    /// It's connected to kirad without contacts.
    fn spawn(&mut self, id: u128, config: &Config) {
        self.spawn_with(id, config, secret(id));
    }

    /// Starts the core `id` with the token secret `secret`.
    fn spawn_with(&mut self, id: u128, config: &Config, secret: Secret) {
        let dht = Dht::new(config.clone(), secret, id as u64, self.now);
        self.nodes.insert(address(id), dht);
        let key_ip_prefix = self.key_routing.then_some(KEY_IP_PREFIX);
        self.event(
            id,
            KiraEvent::Connected(Node {
                id: NodeId::from(id),
                address: address(id),
                key_ip_prefix,
                bucket_size: self.bucket_size,
            }),
        );
    }

    /// Hands `input` to the core at `address` and takes its outputs.
    fn input(&mut self, address: Ipv6Addr, input: Input) {
        let Some(dht) = self.nodes.get_mut(&address) else {
            return;
        };
        dht.handle_input(input, self.now);
        self.take_outputs(address);
    }

    fn take_outputs(&mut self, from: Ipv6Addr) {
        let dht = self.nodes.get_mut(&from).expect("running");
        while let Some(output) = dht.poll_output() {
            match output {
                Output::Datagram { to, datagram } => {
                    *self.sent.entry(from).or_default() += 1;
                    if self.down.contains(&from) || self.down.contains(&to) {
                        continue;
                    }
                    let fate = match &mut self.fault {
                        Some(fault) => {
                            let message = rpc::Message::decode(&datagram).expect("valid");
                            fault(from, to, &message)
                        }
                        None => Fate::Deliver,
                    };
                    match fate {
                        Fate::Deliver => self.in_flight.push_back((to, datagram)),
                        Fate::Drop => {}
                        Fate::Hold => self.held.push((self.now, to, datagram)),
                    }
                }
                Output::Response { id, response } => {
                    assert!(
                        self.responses.insert(id, response).is_none(),
                        "answered twice"
                    );
                }
            }
        }
    }

    /// Delivers the datagrams on the way, and those sent in turn.
    fn settle(&mut self) {
        let mut delivered = 0;
        while let Some((to, datagram)) = self.next_in_flight() {
            delivered += 1;
            assert!(delivered < MAX_DELIVERIES, "the network doesn't settle");
            let to = self.key_route(to);
            if to == address(Self::CLIENT) {
                let message = rpc::Message::decode(&datagram).unwrap();
                let rpc::Body::Response(response) = message.body else {
                    panic!("only responses go to the client");
                };
                self.client.insert(message.nonce, response);
            } else {
                self.input(to, Input::Datagram(datagram));
            }
        }
    }

    /// The next datagram to deliver: the oldest, or a random one while shuffling.
    fn next_in_flight(&mut self) -> Option<(Ipv6Addr, Vec<u8>)> {
        match &mut self.shuffle {
            Some(rng) if !self.in_flight.is_empty() => {
                let index = rng.random_range(0..self.in_flight.len());
                self.in_flight.swap_remove_back(index)
            }
            _ => self.in_flight.pop_front(),
        }
    }

    /// Delivers the datagrams the fault kept back, in the order they were sent.
    fn release(&mut self) {
        for (since, to, datagram) in std::mem::take(&mut self.held) {
            self.max_delay = self.max_delay.max(self.now - since);
            self.in_flight.push_back((to, datagram));
        }
        self.settle();
    }

    /// The node a datagram to `to` is delivered to: the running node closest to the key of
    /// a KeyIP, like key-based routing of the forwarding tier with a complete view.
    fn key_route(&self, to: Ipv6Addr) -> Ipv6Addr {
        if !KEY_IP_PREFIX.contains(&to) {
            return to;
        }
        if let Some(owner) = self.key_owner {
            return owner;
        }
        let key = to.to_bits() & ((1 << 112) - 1);
        self.nodes
            .keys()
            .min_by_key(|node| (node.to_bits() & ((1 << 112) - 1)) ^ key)
            .copied()
            .unwrap_or(to)
    }

    /// The earliest timeout of all cores.
    fn next_timeout(&self) -> Option<Instant> {
        self.nodes.values().filter_map(Dht::poll_timeout).min()
    }

    /// Runs the clock until `deadline`, handling all timeouts until then.
    fn run_until(&mut self, deadline: Instant) {
        self.settle();
        while let Some(due) = self.next_timeout().filter(|due| *due <= deadline) {
            self.now = self.now.max(due);
            let addresses: Vec<Ipv6Addr> = self.nodes.keys().copied().collect();
            for address in addresses {
                let dht = self.nodes.get_mut(&address).expect("running");
                if dht.poll_timeout().is_some_and(|due| due <= self.now) {
                    dht.handle_timeout(self.now);
                    self.take_outputs(address);
                }
            }
            self.settle();
        }
        self.now = self.now.max(deadline);
    }

    /// Advances the clock by `duration`.
    fn advance(&mut self, duration: Duration) {
        self.run_until(self.now + duration);
    }

    fn event(&mut self, id: u128, event: KiraEvent) {
        self.input(address(id), Input::Kira(event));
        self.settle();
    }

    /// Adds valid contacts to the node `id`.
    fn knows(&mut self, id: u128, ids: &[u128]) {
        for other in ids {
            self.event(id, KiraEvent::Contact(ContactEvent::Valid(contact(*other))));
        }
    }

    /// Cuts the node `id` off the network, or attaches it again.
    fn set_down(&mut self, id: u128, down: bool) {
        if down {
            self.down.insert(address(id));
        } else {
            self.down.remove(&address(id));
        }
    }

    /// Number of datagrams sent so far, including lost ones.
    fn sent(&self) -> usize {
        self.sent.values().sum()
    }

    /// Number of datagrams sent by `id` so far, including lost ones.
    fn sent_by(&self, id: u128) -> usize {
        self.sent.get(&address(id)).copied().unwrap_or(0)
    }

    /// Hands `request` to the node `id` without waiting for the answer.
    fn submit(&mut self, id: u128, request: Request) -> RequestId {
        let request_id = RequestId(self.next_request);
        self.next_request += 1;
        self.input(address(id), Input::Request(request_id, request));
        request_id
    }

    /// The answer to `request`, running the clock until it arrives.
    fn response(&mut self, request: RequestId) -> Response {
        let deadline = self.now + MAX_CALL_TIME;
        loop {
            self.settle();
            if let Some(response) = self.responses.remove(&request) {
                return response;
            }
            let due = self
                .next_timeout()
                .filter(|due| *due <= deadline)
                .expect("the request is answered in time");
            self.run_until(due);
        }
    }

    fn call(&mut self, id: u128, request: Request) -> Response {
        let request = self.submit(id, request);
        self.response(request)
    }

    /// Sends a raw request from the client to `via` and returns its response; `None` if
    /// there's none once the network settled.
    fn rpc(&mut self, via: u128, request: rpc::Request) -> Option<rpc::Response> {
        let nonce = self.next_nonce;
        self.next_nonce += 1;
        let datagram = rpc::Message::new(nonce, request).encode().unwrap();
        if !self.down.contains(&address(via)) {
            self.input(address(via), Input::Datagram(datagram));
        }
        self.settle();
        self.client.remove(&nonce)
    }

    fn client_origin() -> Origin {
        Origin {
            id: NodeId::from(Self::CLIENT),
            address: address(Self::CLIENT),
        }
    }

    /// A Publish of the client via `via`.
    fn accept(
        &mut self,
        via: u128,
        key: u128,
        revision: u64,
        mode: WirePublishMode,
    ) -> rpc::Response {
        let request = rpc::Request::Publish(PublishReq {
            origin: Self::client_origin(),
            hops: 0,
            key: NodeId::from(key),
            entry_type: WireEntryType::Single,
            selector: WireSelector::None,
            revision,
            lifetime: Millis(60_000),
            token: Token([1; 32]),
            mode,
        });
        self.rpc(via, request).expect("a response")
    }

    /// A Fetch of the client via `via`.
    fn fetch(&mut self, via: u128, key: u128) -> Option<rpc::Response> {
        let request = rpc::Request::Fetch(FetchReq {
            origin: Self::client_origin(),
            hops: 0,
            key: NodeId::from(key),
            entry_type: WireOption(None),
            selector: WireSelector::None,
            mode: FetchMode::Values,
        });
        self.rpc(via, request)
    }
}

// API methods of the nodes (see Sim::rpc for sending raw requests to the network)
impl Sim {
    fn put(
        &mut self,
        id: u128,
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
        value: &[u8],
    ) -> Result<Duration, api::Error> {
        self.put_with(id, key, entry_type, selector, value, false)
    }

    fn put_request(
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
        value: &[u8],
        keep_alive: bool,
    ) -> Request {
        Request::Put(api::Put {
            key: NodeId::from(key),
            entry_type,
            selector,
            value: value.to_vec(),
            lifetime: Some(Duration::from_secs(600)),
            keep_alive,
        })
    }

    fn put_with(
        &mut self,
        id: u128,
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
        value: &[u8],
        keep_alive: bool,
    ) -> Result<Duration, api::Error> {
        let request = Self::put_request(key, entry_type, selector, value, keep_alive);
        match self.call(id, request)? {
            Answer::Put(granted) => Ok(granted),
            other => panic!("expected a put answer, got {other:?}"),
        }
    }

    fn get(
        &mut self,
        id: u128,
        key: u128,
        selector: Option<api::Selector>,
    ) -> Result<api::Entry, api::Error> {
        let request = Request::Get(api::Get {
            key: NodeId::from(key),
            entry_type: None,
            selector,
        });
        match self.call(id, request)? {
            Answer::Get(entry) => Ok(entry),
            other => panic!("expected a get answer, got {other:?}"),
        }
    }

    /// The values of the entry `key`, or the error.
    fn values(&mut self, id: u128, key: u128) -> Result<Vec<Vec<u8>>, api::Error> {
        let entry = self.get(id, key, None)?;
        Ok(entry
            .elements
            .into_iter()
            .map(|element| element.value)
            .collect())
    }

    fn stat(
        &mut self,
        id: u128,
        key: u128,
        selector: Option<api::Selector>,
    ) -> Result<api::Metadata, api::Error> {
        let request = Request::Stat(api::Stat {
            key: NodeId::from(key),
            entry_type: None,
            selector,
        });
        match self.call(id, request)? {
            Answer::Stat(metadata) => Ok(metadata),
            other => panic!("expected a stat answer, got {other:?}"),
        }
    }

    fn delete(
        &mut self,
        id: u128,
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
    ) -> Result<Duration, api::Error> {
        self.delete_with(id, key, entry_type, selector, false)
    }

    fn delete_with(
        &mut self,
        id: u128,
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
        keep_alive: bool,
    ) -> Result<Duration, api::Error> {
        let request = Request::Delete(api::Delete {
            key: NodeId::from(key),
            entry_type,
            selector,
            lifetime: Some(Duration::from_secs(600)),
            keep_alive,
        });
        match self.call(id, request)? {
            Answer::Delete(lifetime) => Ok(lifetime),
            other => panic!("expected a delete answer, got {other:?}"),
        }
    }

    fn dump(&mut self, id: u128) -> Vec<api::LocalEntry> {
        match self.call(id, Request::DumpLocal) {
            Ok(Answer::DumpLocal(entries)) => entries,
            other => panic!("expected the local entries, got {other:?}"),
        }
    }

    /// Whether the entry `key` is stored on the node `id`.
    fn holds(&mut self, id: u128, key: u128) -> bool {
        self.dump(id)
            .iter()
            .any(|entry| entry.key == NodeId::from(key))
    }

    /// Starts nodes that all know each other.
    fn mesh(&mut self, ids: &[u128], config: &Config) {
        for id in ids {
            self.spawn(*id, config);
        }
        for id in ids {
            let others: Vec<u128> = ids.iter().copied().filter(|other| other != id).collect();
            self.knows(*id, &others);
        }
        self.converge();
    }

    /// Lets the network converge: the churn of nodes meeting each other decays.
    fn converge(&mut self) {
        self.advance(Config::default().neighborhood_churn_time_constant * 10);
    }

    /// Waits out the longest churn delay, which holds back reactions to contact changes.
    fn wait_churn_delay(&mut self) {
        self.advance(Config::default().max_churn_delay + Duration::from_secs(1));
    }

    /// Advances in small steps until `done`, at most by the longest churn delay.
    fn wait_for(&mut self, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = self.now + Config::default().max_churn_delay;
        while !done(self) {
            assert!(self.now < deadline, "not within the longest churn delay");
            self.advance(Duration::from_millis(100));
        }
    }
}

fn identifier(id: &str) -> Option<api::Selector> {
    Some(api::Selector::Identifier(id.to_string()))
}

fn value(response: Option<rpc::Response>) -> Vec<u8> {
    match response {
        Some(rpc::Response::Values(values)) => values.elements.0[0].value.0.clone(),
        other => panic!("expected values, got {other:?}"),
    }
}

const KEY: u128 = 0;

/// The chain 8 -> 2 -> 1 towards [KEY]: 1 is the root, 2 a replica (k = 2).
fn chain(sim: &mut Sim, config: Config) {
    let config = Config {
        redundancy: Some(2),
        ..config
    };
    for id in [8, 2, 1] {
        sim.spawn(id, &config);
    }
    sim.knows(8, &[2]);
    sim.knows(2, &[8, 1]);
    sim.knows(1, &[2]);
    sim.converge();
}

/// k = 3
fn config3() -> Config {
    Config {
        redundancy: Some(3),
        ..Config::default()
    }
}

/// 6 nodes, k = 3; [KEY] is closest to 1, 2 and 3.
fn six(sim: &mut Sim) {
    sim.mesh(&[1, 2, 3, 4, 5, 6], &config3());
}

/// The isolated node 128 stores KEY, then learns 1, the closest node to the key, and
/// 129, 130 and 131, its own 3 closest contacts: it seeds 1, then drains the entry, as it
/// isn't a replica anymore.
fn rejoin_128(sim: &mut Sim, config: &Config) {
    sim.mesh(&[129, 130, 131], config);
    sim.spawn(128, config);
    sim.event(128, KiraEvent::Disconnected);
    sim.put(128, KEY, EntryType::Single, None, b"a").unwrap();
    sim.event(
        128,
        KiraEvent::Connected(Node {
            id: NodeId::from(128),
            address: address(128),
            key_ip_prefix: None,
            bucket_size: sim.bucket_size,
        }),
    );
    sim.knows(128, &[1, 129, 130, 131]);
}

impl Sim {
    /// Lets the node `id` hand its draining entry `key` over now, like its re-replication
    /// rounds do.
    fn handover(&mut self, id: u128, key: u128) {
        let dht = self.nodes.get_mut(&address(id)).expect("running");
        // the core's clock is the time of its last input or timeout
        dht.handle_timeout(self.now);
        dht.handover(NodeId::from(key));
        self.take_outputs(address(id));
    }
}

/// 128 drains KEY: all attempts of the seeding and handover to 1 failed while 1 was
/// unreachable.
fn failed_handover_from_128(sim: &mut Sim) {
    let config = Config {
        redundancy: Some(3),
        // no re-replication rounds within the test
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    sim.spawn(1, &config);
    sim.set_down(1, true);
    rejoin_128(sim, &config);
    sim.advance(Duration::from_secs(200));
    sim.set_down(1, false);
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);
}

// ---------------------------------------------------------------------------
// Section 6: the application interface
// ---------------------------------------------------------------------------

/// The module checks the arguments of an operation against the entry type before it
/// sends anything (Section 6.1); it doesn't translate between index and identifier.
#[test]
fn arguments_are_checked_before_anything_is_sent() {
    let mut sim = Sim::new();
    chain(&mut sim, Config::default());
    let sent = sim.sent_by(8);
    let index = Some(api::Selector::Index(0));
    assert_eq!(
        sim.put(8, KEY, EntryType::Single, index.clone(), b"v"),
        Err(api::Error::invalid_argument("selector"))
    );
    assert_eq!(
        sim.put(8, KEY, EntryType::Array, None, b"v"),
        Err(api::Error::invalid_argument("selector"))
    );
    assert_eq!(
        sim.put(8, KEY, EntryType::Dictionary, index.clone(), b"v"),
        Err(api::Error::Unsupported)
    );
    assert_eq!(
        sim.delete(8, KEY, EntryType::Array, identifier("a")),
        Err(api::Error::Unsupported)
    );
    assert_eq!(sim.sent_by(8), sent);
}

#[test]
fn put_and_get_across_nodes() {
    let mut sim = Sim::new();
    six(&mut sim);

    let granted = sim.put(6, KEY, EntryType::Single, None, b"hello").unwrap();
    assert_eq!(granted, Duration::from_secs(600));
    for id in 1..=6 {
        assert_eq!(sim.values(id, KEY), Ok(vec![b"hello".to_vec()]));
    }
    // stored at the root and its k closest contacts to the key only
    let holders: Vec<u128> = (1..=6).filter(|id| sim.holds(*id, KEY)).collect();
    assert_eq!(holders, vec![1, 2, 3, 4]);
    assert_eq!(sim.dump(1)[0].role, api::Role::Root);
    assert_eq!(sim.dump(2)[0].role, api::Role::Replica);

    let stat = sim.stat(6, KEY, None).unwrap();
    assert!(stat.owned && stat.exists);
    assert_eq!(stat.entry_type, EntryType::Single);
    assert!(!sim.stat(4, KEY, None).unwrap().owned);
    assert_eq!(sim.values(4, 9), Err(api::Error::NotFound));
}

#[test]
fn calls_take_effect_in_call_order() {
    let mut sim = Sim::new();
    six(&mut sim);
    let owner = 6;

    let requests: Vec<RequestId> = [b"1", b"2", b"3"]
        .into_iter()
        .map(|value| {
            let put = Sim::put_request(KEY, EntryType::Single, None, value, false);
            sim.submit(owner, put)
        })
        .collect();
    for request in requests {
        assert!(sim.response(request).is_ok());
    }
    assert_eq!(sim.values(1, KEY), Ok(vec![b"3".to_vec()]));
}

#[test]
fn dictionaries_and_arrays() {
    let mut sim = Sim::new();
    six(&mut sim);
    let (alice, bob, reader) = (4, 5, 6);

    sim.put(alice, KEY, EntryType::Dictionary, identifier("a"), b"1")
        .unwrap();
    sim.put(bob, KEY, EntryType::Dictionary, identifier("b"), b"2")
        .unwrap();
    assert_eq!(
        sim.put(bob, KEY, EntryType::Dictionary, identifier("a"), b"x"),
        Err(api::Error::PermissionDenied)
    );
    assert_eq!(
        sim.values(reader, KEY),
        Ok(vec![b"1".to_vec(), b"2".to_vec()])
    );
    let pair = sim.get(reader, KEY, identifier("b")).unwrap();
    assert_eq!(pair.elements[0].selector, identifier("b"));
    let stat = sim.stat(bob, KEY, identifier("b")).unwrap();
    assert!(stat.owned && stat.element.is_some_and(|element| element.exists));

    // deleting the whole dictionary deletes only the own pairs
    sim.delete(alice, KEY, EntryType::Dictionary, None).unwrap();
    assert_eq!(sim.values(reader, KEY), Ok(vec![b"2".to_vec()]));

    let index = |i| Some(api::Selector::Index(i));
    sim.put(alice, 7, EntryType::Array, index(2), b"x").unwrap();
    sim.put(alice, 7, EntryType::Array, index(0), b"y").unwrap();
    assert_eq!(
        sim.values(reader, 7),
        Ok(vec![b"y".to_vec(), b"x".to_vec()])
    );
    sim.delete(alice, 7, EntryType::Array, index(0)).unwrap();
    assert_eq!(sim.values(reader, 7), Ok(vec![b"x".to_vec()]));
}

/// Without contacts or kirad, a node is the root of every key for its own operations.
#[test]
fn isolated_node_is_root_of_every_key() {
    let mut sim = Sim::new();
    sim.spawn(1, &Config::default());
    sim.put(1, KEY, EntryType::Single, None, b"a").unwrap();
    assert_eq!(sim.values(1, KEY), Ok(vec![b"a".to_vec()]));
    let dump = sim.dump(1);
    assert_eq!(dump.len(), 1);
    assert_eq!(dump[0].role, api::Role::Root);

    sim.event(1, KiraEvent::Disconnected);
    assert_eq!(sim.values(1, KEY), Ok(vec![b"a".to_vec()]));
    sim.put(1, 7, EntryType::Single, None, b"b").unwrap();
    assert_eq!(sim.values(1, 7), Ok(vec![b"b".to_vec()]));
    sim.delete(1, KEY, EntryType::Single, None).unwrap();
    assert_eq!(sim.values(1, KEY), Err(api::Error::NotFound));
    assert!(
        sim.dump(1)
            .iter()
            .all(|entry| entry.role == api::Role::Root)
    );
    // answered without a single datagram
    assert_eq!(sim.sent(), 0);
}

/// An entry stored while disconnected reaches its root once the node reconnects.
#[test]
fn entries_stored_while_disconnected_reach_the_root() {
    let mut sim = Sim::new();
    six(&mut sim);
    sim.spawn(9, &config3());
    sim.event(9, KiraEvent::Disconnected);
    sim.put(9, KEY, EntryType::Single, None, b"a").unwrap();
    assert_eq!(sim.values(5, KEY), Err(api::Error::NotFound));

    sim.event(
        9,
        KiraEvent::Connected(Node {
            id: NodeId::from(9),
            address: address(9),
            key_ip_prefix: None,
            bucket_size: sim.bucket_size,
        }),
    );
    // 1 is the root of KEY and appears first
    sim.knows(9, &[1, 2, 3, 4, 5, 6]);
    sim.wait_churn_delay();
    assert_eq!(sim.values(5, KEY), Ok(vec![b"a".to_vec()]));
    // 6 nodes are closer to the key, so 9 isn't a replica and handed the entry over
    assert_eq!(sim.dump(9)[0].role, api::Role::Dislodged);
}

/// The cores are deterministic: the same inputs at the same times give the same
/// datagrams.
#[test]
fn simulations_repeat_exactly() {
    fn run() -> (Vec<(Ipv6Addr, usize)>, Vec<api::LocalEntry>) {
        let mut sim = Sim::new();
        let config = Config {
            redundancy: Some(3),
            restore_interval: Duration::from_secs(60),
            ..Config::default()
        };
        sim.mesh(&[1, 2, 3, 4, 5, 6], &config);
        sim.put_with(6, KEY, EntryType::Single, None, b"v", true)
            .unwrap();
        sim.put(5, 7, EntryType::Dictionary, identifier("a"), b"w")
            .unwrap();
        sim.spawn(3, &config);
        sim.knows(3, &[1, 2, 4, 5, 6]);
        sim.advance(Duration::from_secs(3000));
        let sent = sim.sent.iter().map(|(a, n)| (*a, *n)).collect();
        (sent, sim.dump(3))
    }
    assert_eq!(run(), run());
}

// ---------------------------------------------------------------------------
// Section 9: routing of requests
// ---------------------------------------------------------------------------

#[test]
fn publish_is_routed_to_root_and_replicated() {
    let mut sim = Sim::new();
    chain(&mut sim, Config::default());

    let sent_by_root = sim.sent_by(1);
    let response = sim.accept(8, KEY, 1, WirePublishMode::Write(Bytes(b"v".to_vec())));
    assert_eq!(
        response,
        rpc::Response::Published(PublishRsp {
            created: true,
            lifetime: Millis(60_000),
        })
    );
    // the response and one direct store to the other replica, no digest round trip
    assert_eq!(sim.sent_by(1) - sent_by_root, 2);

    // the root replicated to 2, which answers fetches on the path
    assert_eq!(value(sim.fetch(2, KEY)), b"v");
    sim.set_down(1, true);
    assert_eq!(value(sim.fetch(8, KEY)), b"v");
}

#[test]
fn root_answers_not_found_and_errors() {
    let mut sim = Sim::new();
    chain(&mut sim, Config::default());

    assert_eq!(
        sim.fetch(8, KEY),
        Some(rpc::Response::Error(rpc::RpcError::NotFound))
    );
    sim.accept(8, KEY, 5, WirePublishMode::Write(Bytes(b"v".to_vec())));
    assert_eq!(
        sim.accept(8, KEY, 4, WirePublishMode::Refresh),
        rpc::Response::Error(rpc::RpcError::Outdated { revision: 5 })
    );
    assert_eq!(
        sim.accept(8, KEY, 6, WirePublishMode::Delete),
        rpc::Response::Published(PublishRsp {
            created: false,
            lifetime: Millis(60_000),
        })
    );
    // the tombstone reached the replica, which answers NotFound on the path
    sim.set_down(1, true);
    assert_eq!(
        sim.fetch(8, KEY),
        Some(rpc::Response::Error(rpc::RpcError::NotFound))
    );
}

/// A replica on the path answers only if it holds the selected element, a value or a
/// tombstone: it may lack an element the root holds, so it forwards lookups of missing
/// elements to the root.
#[test]
fn replicas_forward_fetches_of_missing_elements() {
    let mut sim = Sim::new();
    chain(&mut sim, Config::default());
    // the root of both keys is 1, 2 is a replica on the path from 8
    const ARRAY: u128 = 1;
    let index = |i| Some(api::Selector::Index(i));
    sim.put(8, KEY, EntryType::Dictionary, identifier("x"), b"1")
        .unwrap();
    sim.put(8, ARRAY, EntryType::Array, index(0), b"1").unwrap();

    let sent_by_root = sim.sent_by(1);
    assert_eq!(sim.get(8, KEY, identifier("z")), Err(api::Error::NotFound));
    assert_eq!(sim.get(8, ARRAY, index(5)), Err(api::Error::NotFound));
    // the root answered both
    assert_eq!(sim.sent_by(1) - sent_by_root, 2);
}

/// With key-based routing, the origin sends a Publish to the KeyIP of its key: it reaches
/// the root without passing the DHT modules in between. A Fetch still goes hop by hop, so
/// that replicas on the path can answer it.
#[test]
fn publish_is_routed_by_key_ip() {
    let mut sim = Sim::new();
    sim.key_routing = true;
    chain(&mut sim, Config::default());
    let sent = sim.sent_by(2);
    sim.put(8, KEY, EntryType::Single, None, b"v").unwrap();
    // 2 forwarded the Stat that learns the revision, but not the Publish
    assert_eq!(sim.sent_by(2) - sent, 1);
    assert!(sim.holds(1, KEY));
    assert_eq!(sim.values(8, KEY), Ok(vec![b"v".to_vec()]));
}

/// The node a KeyIP is delivered to forwards a Publish to the NodeIP of a closer contact it
/// knows, e.g. while kirad's view lags behind: a KeyIP would be delivered to itself again.
#[test]
fn key_routed_publish_is_forwarded_by_node_ip() {
    let mut sim = Sim::new();
    sim.key_routing = true;
    chain(&mut sim, Config::default());
    // key-based routing delivers to 2, which knows 1, the root
    sim.key_owner = Some(address(2));
    sim.put(8, KEY, EntryType::Single, None, b"v").unwrap();
    assert!(sim.holds(1, KEY));
    assert_eq!(sim.values(8, KEY), Ok(vec![b"v".to_vec()]));
}

#[test]
fn hop_limit_stops_routing() {
    let mut sim = Sim::new();
    chain(
        &mut sim,
        Config {
            max_hops: 1,
            ..Config::default()
        },
    );

    // 8 forwards (hop 1), 2 must not forward again
    assert_eq!(
        sim.fetch(8, KEY),
        Some(rpc::Response::Error(rpc::RpcError::HopLimit))
    );
    // 2 is one hop closer
    assert_eq!(
        sim.fetch(2, KEY),
        Some(rpc::Response::Error(rpc::RpcError::NotFound))
    );
}

#[test]
fn disconnected_node_answers_routed_requests() {
    let mut sim = Sim::new();
    chain(&mut sim, Config::default());
    sim.event(8, KiraEvent::Disconnected);
    assert_eq!(
        sim.fetch(8, KEY),
        Some(rpc::Response::Error(rpc::RpcError::NotFound))
    );
}

#[test]
fn unreachable_root() {
    let mut sim = Sim::new();
    six(&mut sim);
    sim.set_down(1, true);
    let start = sim.now;
    assert_eq!(
        sim.put(6, KEY, EntryType::Single, None, b"a"),
        Err(api::Error::Timeout)
    );
    // a routed request waits 0.5, 1, 2, 4, 8 and 16 s, each jittered by 0.5–1.5×
    let policy = Config::default().key_routed_retry;
    let total = policy.first_wait * (2u32.pow(policy.retries + 1) - 1);
    let took = sim.now - start;
    assert!(total / 2 <= took && took <= total * 3 / 2, "took {took:?}");
    assert_eq!(
        sim.put(6, KEY, EntryType::Single, None, &[0; 20_000]),
        Err(api::Error::TooLarge)
    );
}

/// The origin repeats a routed request that got no response: a lost datagram doesn't fail
/// the operation.
#[test]
fn origin_repeats_lost_requests() {
    let mut sim = Sim::new();
    six(&mut sim);
    sim.set_down(1, true);
    let put = sim.submit(
        6,
        Sim::put_request(KEY, EntryType::Single, None, b"a", false),
    );
    sim.advance(Config::default().key_routed_retry.first_wait / 4);
    sim.set_down(1, false);
    assert!(matches!(sim.response(put), Ok(Answer::Put(_))));
    assert_eq!(sim.values(6, KEY), Ok(vec![b"a".to_vec()]));
}

// ---------------------------------------------------------------------------
// Section 10: publication by the data owner
// ---------------------------------------------------------------------------

#[test]
fn only_the_owner_changes_an_entry() {
    let mut sim = Sim::new();
    six(&mut sim);
    let (owner, other) = (5, 6);

    sim.put(owner, KEY, EntryType::Single, None, b"a").unwrap();
    assert_eq!(
        sim.put(other, KEY, EntryType::Single, None, b"b"),
        Err(api::Error::PermissionDenied)
    );
    assert_eq!(
        sim.delete(other, KEY, EntryType::Single, None),
        Err(api::Error::PermissionDenied)
    );
    assert_eq!(
        sim.put(
            other,
            KEY,
            EntryType::Array,
            Some(api::Selector::Index(0)),
            b"b"
        ),
        Err(api::Error::Unsupported)
    );

    let granted = sim.put(owner, KEY, EntryType::Single, None, b"c").unwrap();
    // the tombstone expires with the entry
    let tombstone = sim.delete(owner, KEY, EntryType::Single, None).unwrap();
    assert!(Duration::ZERO < tombstone && tombstone <= granted);
    assert_eq!(sim.values(other, KEY), Err(api::Error::NotFound));
    // the tombstone keeps the key until it expires
    assert_eq!(
        sim.put(other, KEY, EntryType::Single, None, b"d"),
        Err(api::Error::PermissionDenied)
    );
    sim.put(owner, KEY, EntryType::Single, None, b"e").unwrap();
    assert_eq!(sim.values(other, KEY), Ok(vec![b"e".to_vec()]));
}

#[test]
fn owner_relearns_its_revision_after_a_restart() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[1, 2, 3, 4, 5], &config);
    sim.spawn(6, &config);
    sim.knows(6, &[1, 2, 3, 4, 5]);
    for id in 1..=5 {
        sim.knows(id, &[6]);
    }
    for value in [b"a", b"b", b"c"] {
        sim.put(6, KEY, EntryType::Single, None, value).unwrap();
    }

    // restarted with the same secret but without revisions
    sim.spawn(6, &config);
    sim.knows(6, &[1, 2, 3, 4, 5]);
    sim.put(6, KEY, EntryType::Single, None, b"d").unwrap();
    assert_eq!(sim.values(1, KEY), Ok(vec![b"d".to_vec()]));
    sim.delete(6, KEY, EntryType::Single, None).unwrap();
}

#[test]
fn keep_alive_outlives_the_granted_lifetime() {
    let mut sim = Sim::new();
    six(&mut sim);
    let owner = 6;
    sim.put_with(owner, KEY, EntryType::Single, None, b"kept", true)
        .unwrap();
    sim.put_with(owner, 7, EntryType::Single, None, b"not", false)
        .unwrap();

    // granted 600 s, refreshed at least every 300 s
    sim.advance(Duration::from_secs(2000));
    assert_eq!(sim.values(1, KEY), Ok(vec![b"kept".to_vec()]));
    assert_eq!(sim.values(1, 7), Err(api::Error::NotFound));
    let lifetime = sim.get(1, KEY, None).unwrap().elements[0].lifetime;
    assert!(lifetime > Duration::from_secs(300), "{lifetime:?}");

    // deleting stops it
    sim.delete(owner, KEY, EntryType::Single, None).unwrap();
    sim.advance(Duration::from_secs(2000));
    assert_eq!(sim.values(1, KEY), Err(api::Error::NotFound));
}

#[test]
fn keep_alive_stores_a_lost_entry_again() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[1, 2, 3, 4, 5, 6], &config);
    sim.put_with(6, KEY, EntryType::Single, None, b"kept", true)
        .unwrap();

    // the root and its k closest contacts restart empty
    for id in [1, 2, 3, 4] {
        sim.spawn(id, &config);
        let others: Vec<u128> = (1..=6).filter(|other| *other != id).collect();
        sim.knows(id, &others);
    }
    assert_eq!(sim.values(4, KEY), Err(api::Error::NotFound));

    sim.advance(Duration::from_secs(400));
    assert_eq!(sim.values(4, KEY), Ok(vec![b"kept".to_vec()]));
}

/// A kept-alive delete keeps the element deleted and reserved for its owner beyond the
/// lifetime of the tombstone, even if the root lost it, and a later put of the owner
/// writes the value over it.
#[test]
fn kept_alive_deletes_keep_the_key_reserved() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[1, 2, 3, 4, 5, 6], &config);
    // a delete of a key that doesn't exist creates the tombstone
    sim.delete_with(6, KEY, EntryType::Single, None, true)
        .unwrap();
    assert_eq!(sim.values(4, KEY), Err(api::Error::NotFound));

    // the root and its k closest contacts restart empty
    for id in [1, 2, 3, 4] {
        sim.spawn(id, &config);
        let others: Vec<u128> = (1..=6).filter(|other| *other != id).collect();
        sim.knows(id, &others);
    }
    // beyond the lifetime of the tombstone, the refreshes recreated it
    sim.advance(Duration::from_secs(900));
    assert_eq!(
        sim.put(5, KEY, EntryType::Single, None, b"other"),
        Err(api::Error::PermissionDenied)
    );
    assert_eq!(sim.values(4, KEY), Err(api::Error::NotFound));

    sim.put(6, KEY, EntryType::Single, None, b"mine").unwrap();
    assert_eq!(sim.values(4, KEY), Ok(vec![b"mine".to_vec()]));
}

#[test]
fn keep_alive_stops_when_another_node_owns_the_key() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[1, 2, 3, 4, 5, 6], &config);
    sim.put_with(6, KEY, EntryType::Single, None, b"first", true)
        .unwrap();

    // the replicas lose the entry and another node claims the key meanwhile
    for id in [1, 2, 3] {
        sim.spawn(id, &config);
        let others: Vec<u128> = (1..=6).filter(|other| *other != id).collect();
        sim.knows(id, &others);
    }
    sim.put_with(5, KEY, EntryType::Single, None, b"second", true)
        .unwrap();

    // the first owner's refresh is rejected, so it gives up and sends nothing anymore
    sim.advance(Duration::from_secs(400));
    assert_eq!(sim.values(4, KEY), Ok(vec![b"second".to_vec()]));
    let sent = sim.sent_by(6);
    sim.advance(Duration::from_secs(2000));
    assert_eq!(sim.sent_by(6), sent);
    assert_eq!(sim.values(4, KEY), Ok(vec![b"second".to_vec()]));
}

// ---------------------------------------------------------------------------
// Section 12.1: the sync exchange
// ---------------------------------------------------------------------------

#[test]
fn syncs_are_chunked() {
    let unit = |size| WireUnit {
        digest: WireDigest {
            key: WireOption(None),
            revision: 1,
            exists: true,
            remaining: Millis(1000),
            token: Token([0; 32]),
        },
        value: WireUnitValue::Bytes(Bytes(vec![0; size])),
    };
    assert_eq!(chunks(Vec::new(), unit_size).len(), 0);
    assert_eq!(chunks(vec![unit(10); 3], unit_size).len(), 1);
    let sizes: Vec<usize> = chunks(vec![unit(20_000); 5], unit_size)
        .iter()
        .map(Vec::len)
        .collect();
    assert_eq!(sizes, vec![2, 2, 1]);
    // every chunk fits into a datagram
    for chunk in chunks(vec![unit(16 * 1024); 7], unit_size) {
        let message = rpc::Message::new(
            1,
            rpc::Request::Sync(SyncReq {
                origin: Origin {
                    id: NodeId::from(1),
                    address: address(1),
                },
                key: NodeId::from(1),
                entry_type: WireEntryType::Single,
                acknowledge: true,
                content: SyncContent::Values(List(chunk)),
            }),
        );
        assert!(message.encode().unwrap().len() <= crate::rpc::MAX_DATAGRAM);
    }
}

/// The values of a large Dictionary don't fit into one proactive Sync: they are sent
/// in chunks, each acknowledged before the next.
#[test]
fn large_seedings_are_sent_in_chunks() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[2, 3, 4, 5], &config);
    // two pairs of the largest value fit into one datagram
    let value = vec![7; config.max_value_size];
    for id in 0..8 {
        sim.put(
            5,
            KEY,
            EntryType::Dictionary,
            identifier(&id.to_string()),
            &value,
        )
        .unwrap();
    }

    sim.spawn(1, &config);
    sim.knows(1, &[2, 3, 4, 5]);
    for id in 2..=5 {
        sim.knows(id, &[1]);
    }
    let sent_by_others = sim.sent_by(3) + sim.sent_by(4);
    sim.wait_churn_delay();
    assert_eq!(sim.dump(1)[0].elements.len(), 8);
    // one acknowledgement per chunk and no Pull; as root, 1 replicates the received pairs
    // once by a digest at its other replicas 3 and 4, which hold them already
    sim.advance(Duration::from_secs(10));
    // 5 isn't a replica anymore and hands the entry over: one more acknowledgement
    assert_eq!(sim.sent_by(1), 4 + 2 + 1);
    assert_eq!(sim.sent_by(3) + sim.sent_by(4), sent_by_others);
}

/// The values of a large Dictionary don't fit into one Pulled response: the receiver of
/// a digest pulls the remaining pairs again.
#[test]
fn large_digests_are_pulled_in_rounds() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(60),
        ..Config::default()
    };
    sim.spawn(1, &config);
    let value = vec![7; config.max_value_size];
    for id in 0..8 {
        sim.put(
            1,
            KEY,
            EntryType::Dictionary,
            identifier(&id.to_string()),
            &value,
        )
        .unwrap();
    }

    // the DHT module of 2 is down during all attempts of the seeding; 1 stays
    // root
    sim.spawn(2, &config);
    sim.set_down(2, true);
    sim.knows(2, &[1]);
    sim.knows(1, &[2]);
    sim.advance(Duration::from_secs(300));
    sim.set_down(2, false);
    assert!(!sim.holds(2, KEY));

    // the next re-replication of 1, a digest; the ones sent while 2 was down count as
    // recent syncs
    let sent = sim.sent_by(2);
    let deadline = sim.now + config.restore_interval * 2;
    while sim
        .dump(2)
        .first()
        .is_none_or(|entry| entry.elements.len() < 8)
    {
        assert!(sim.now < deadline, "not pulled");
        sim.advance(Duration::from_secs(1));
    }
    // one Pull per round
    assert_eq!(sim.sent_by(2) - sent, 4);
}

// ---------------------------------------------------------------------------
// Section 12.2: seeding
// ---------------------------------------------------------------------------

#[test]
fn entries_move_to_a_closer_new_node() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[2, 3, 4, 5, 6], &config);
    sim.put(6, KEY, EntryType::Single, None, b"v").unwrap();

    // 1 is closer than the root 2 and gets the entry from it
    sim.spawn(1, &config);
    sim.knows(1, &[2, 3, 4, 5, 6]);
    for id in 2..=6 {
        sim.knows(id, &[1]);
    }
    sim.wait_churn_delay();
    assert!(sim.holds(1, KEY));
    assert_eq!(sim.dump(1)[0].role, api::Role::Root);

    // 4 knows 3 nodes closer to the key now, but stays a replica: 1, the closest node
    // to the key, is among its 3 closest contacts (5, 6 and 1)
    sim.advance(config.collect_interval * 2);
    assert_eq!(sim.dump(4)[0].role, api::Role::Replica);
    assert!(sim.holds(2, KEY) && sim.holds(3, KEY));
    assert_eq!(sim.values(6, KEY), Ok(vec![b"v".to_vec()]));
}

/// The seeding is acknowledged and repeated until the new contact's
/// DHT module answers.
#[test]
fn seeding_reaches_a_contact_whose_dht_starts_late() {
    let mut sim = Sim::new();
    // no re-replication within the test
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    sim.mesh(&[2, 3, 4, 5], &config);
    sim.put(5, KEY, EntryType::Single, None, b"v").unwrap();

    // kirad of 1 is up and reported as contact, its DHT module isn't yet
    sim.spawn(1, &config);
    sim.knows(1, &[2, 3, 4, 5]);
    sim.set_down(1, true);
    for id in 2..=5 {
        sim.knows(id, &[1]);
    }
    sim.advance(Duration::from_secs(2));
    sim.set_down(1, false);
    assert!(!sim.holds(1, KEY));

    // the retries of the seeding Sync reach it within the next doubled waits
    sim.advance(Duration::from_secs(10));
    assert!(sim.holds(1, KEY));
}

/// Under churn of its closest contacts, the root answers a put and replicates it at once:
/// the churn delay holds back only messages triggered by contact changes, and a delayed
/// Replicate would let replicas answer reads with the old value.
#[test]
fn churn_doesnt_delay_replication() {
    let mut sim = Sim::new();
    // 4 observed contacts; no re-replication within the test
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    sim.bucket_size = 1;
    sim.mesh(&[2, 3, 4, 5], &config);

    // the contact 3 of the root 2 flaps 5 times: 10 changes saturate the signal
    for _ in 0..5 {
        sim.event(2, KiraEvent::Contact(ContactEvent::Invalid(contact(3))));
        sim.knows(2, &[3]);
    }
    let delay = sim.nodes[&address(2)].churn_delay();
    assert!(delay > Duration::from_secs(3), "{delay:?}");

    let start = sim.now;
    sim.put(5, KEY, EntryType::Single, None, b"v").unwrap();
    assert!(sim.now - start < Duration::from_secs(1));
    assert!(sim.holds(2, KEY) && sim.holds(3, KEY) && sim.holds(4, KEY));
}

/// Under churn of its closest contacts, a root delays the seeding at a new
/// contact instead of dropping it.
#[test]
fn churn_delays_seeding() {
    let mut sim = Sim::new();
    // 4 observed contacts; no re-replication within the test
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    sim.bucket_size = 1;
    sim.mesh(&[2, 3, 4, 5], &config);
    sim.put(5, KEY, EntryType::Single, None, b"v").unwrap();

    // the contact 3 of the root 2 flaps 5 times: 10 changes saturate the signal
    for _ in 0..5 {
        sim.event(2, KiraEvent::Contact(ContactEvent::Invalid(contact(3))));
        sim.knows(2, &[3]);
    }
    let delay = sim.nodes[&address(2)].churn_delay();
    assert!(delay > Duration::from_secs(3), "{delay:?}");

    sim.spawn(1, &config);
    sim.knows(1, &[2, 3, 4, 5]);
    sim.knows(2, &[1]);
    assert!(!sim.holds(1, KEY));
    sim.advance(delay + Duration::from_secs(1));
    assert!(sim.holds(1, KEY));
}

/// A seeding Sync is retried by the direct retry policy: each attempt waits twice as long
/// as the one before, from about 0.5 s, and the next one goes out right away.
#[test]
fn seeding_backs_off() {
    let mut sim = Sim::new();
    // no re-replication within the test
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    sim.mesh(&[2, 3, 4, 5], &config);
    sim.put(5, KEY, EntryType::Single, None, b"v").unwrap();

    sim.spawn(1, &config);
    sim.set_down(1, true);
    sim.knows(1, &[2, 3, 4, 5]);
    let sent = sim.sent_by(2);
    // only the root 2 syncs at the new contact, after the churn delay of its appearance
    sim.knows(2, &[1]);
    while sim.sent_by(2) == sent {
        sim.advance(Duration::from_millis(100));
    }
    let start = sim.now;
    let mut attempts = vec![(sim.sent_by(2) - sent, Duration::ZERO)];
    for _ in 0..1000 {
        sim.advance(Duration::from_millis(100));
        if sim.sent_by(2) - sent > attempts.len() {
            attempts.push((sim.sent_by(2) - sent, sim.now - start));
        }
    }
    let times: Vec<Duration> = attempts.iter().map(|(_, at)| *at).collect();
    let policy = config.direct_retry;
    assert_eq!(attempts.len() as u32, policy.retries + 1, "{times:?}");
    let step = Duration::from_millis(100);
    for (i, pair) in times.windows(2).enumerate() {
        let backoff = policy.first_wait * 2u32.pow(i as u32);
        let gap = pair[1] - pair[0];
        // ±50 % jitter and the steps of the clock; no churn delay in the retries
        assert!(
            gap + step >= backoff / 2 && gap <= backoff * 3 / 2 + step,
            "{times:?}"
        );
    }
}

/// A new contact whose DHT module comes up after the first retries of the seeding
/// still gets the proactive sync from a later retry.
#[test]
fn seeding_reaches_a_contact_up_late() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    sim.mesh(&[2, 3, 4, 5], &config);
    sim.put(5, KEY, EntryType::Single, None, b"v").unwrap();

    sim.spawn(1, &config);
    sim.set_down(1, true);
    sim.knows(1, &[2, 3, 4, 5]);
    for id in 2..=5 {
        sim.knows(id, &[1]);
    }
    // the last retry goes out after at least half of 0.5 + 1 + 2 + 4 + 8 s
    sim.advance(Duration::from_secs(7));
    sim.set_down(1, false);
    assert!(!sim.holds(1, KEY));
    sim.advance(Duration::from_secs(60));
    assert!(sim.holds(1, KEY));
}

/// A root that learns of a closer node seeds it and stays a replica: if the seeding fails,
/// re-replication gives the entry to the new root.
#[test]
fn root_seeding_a_closer_contact_stays_replica() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(60),
        ..Config::default()
    };
    sim.spawn(2, &config);
    sim.put(2, KEY, EntryType::Single, None, b"v").unwrap();
    sim.spawn(1, &config);
    sim.set_down(1, true);
    sim.knows(1, &[2]);
    // 1 is closer to the key: 2 seeds it and is a replica
    sim.knows(2, &[1]);
    assert_eq!(sim.dump(2)[0].role, api::Role::Replica);

    // all attempts of the seeding fail
    sim.advance(Duration::from_secs(200));
    assert!(!sim.holds(1, KEY));
    sim.set_down(1, false);
    sim.advance(Duration::from_secs(120));
    assert!(sim.holds(1, KEY));
    assert_eq!(sim.dump(2)[0].role, api::Role::Replica);
}

/// A replaced contact counts as gone: a node that wasn't root before doesn't seed the
/// contact replacing a closer one.
#[test]
fn replaced_contacts_dont_make_a_replica_seed() {
    let mut sim = Sim::new();
    let config = config3();
    for id in [1, 2, 4] {
        sim.spawn(id, &config);
    }
    sim.knows(2, &[4]);
    sim.knows(4, &[2]);
    sim.converge();
    sim.put(4, KEY, EntryType::Single, None, b"v").unwrap();
    assert_eq!(sim.dump(4)[0].role, api::Role::Replica);

    let sent = sim.sent_by(4);
    sim.event(
        4,
        KiraEvent::Contact(ContactEvent::Replaced {
            old: contact(2),
            new: contact(1),
        }),
    );
    sim.settle();
    assert_eq!(sim.sent_by(4), sent);
    assert!(!sim.holds(1, KEY));
}

// ---------------------------------------------------------------------------
// Section 12.3: forwarding
// ---------------------------------------------------------------------------

/// An entry a replica received reaches the root the sender doesn't know, although the
/// syncs of the sender suppress the re-replication of the replica.
/// A replica forwards values it received by an acknowledged Sync only to its closest
/// contact, by an acknowledged digest; the root replicates them once at its other
/// replicas, which pull them and forward nothing.
#[test]
fn forwarding_goes_to_the_closest_contact_and_the_root_replicates() {
    let mut sim = Sim::new();
    let config = Config::default();
    // 1 is the root of KEY; the replicas 2 to 6 know each other
    sim.mesh(&[1, 2, 3, 4, 5, 6], &config);
    sim.spawn(8, &config);
    // isolated, 8 is the root of every key
    sim.put(8, KEY, EntryType::Single, None, b"8").unwrap();

    // 8 only knows 2 and seeds it, taking it for the root
    sim.knows(8, &[2]);
    sim.knows(2, &[8]);
    sim.wait_for(|sim| sim.holds(2, KEY));
    let sent_by_2 = sim.sent_by(2);
    let sent_by_others: usize = (3..=6).map(|id| sim.sent_by(id)).sum();
    sim.converge();

    // 2: the acknowledged digest to 1 and the Pulled answering 1's Pull
    assert_eq!(sim.sent_by(2) - sent_by_2, 2);
    // 3 to 6 each pull once from 1, after its digest, and forward nothing
    let pulls: usize = (3..=6).map(|id| sim.sent_by(id)).sum::<usize>() - sent_by_others;
    assert_eq!(pulls, 4);
    for id in 1..=6 {
        assert_eq!(sim.values(id, KEY), Ok(vec![b"8".to_vec()]), "{id}");
    }
}

#[test]
fn received_entries_reach_the_root_behind_the_sender() {
    let mut sim = Sim::new();
    let config = Config::default();
    // 1 is the root of KEY; 2 knows it, 8 only knows 2
    for id in [1, 2, 8] {
        sim.spawn(id, &config);
    }
    sim.knows(1, &[2]);
    sim.knows(2, &[1]);
    // isolated, 8 is the root of every key
    sim.put(8, KEY, EntryType::Dictionary, identifier("8"), b"8")
        .unwrap();

    // 8 syncs at 2, which knew 1 before it held the entry
    sim.knows(8, &[2]);
    sim.knows(2, &[8]);
    sim.wait_for(|sim| sim.holds(2, KEY));
    // 2 forwards it after a jittered delay of about 3 s
    assert!(!sim.holds(1, KEY));
    sim.advance(Duration::from_secs(5));

    assert!(sim.holds(1, KEY));
    assert_eq!(sim.values(1, KEY), Ok(vec![b"8".to_vec()]));
}

/// The elements of a key received in several datagrams are forwarded at once.
#[test]
fn received_elements_are_forwarded_at_once() {
    let mut sim = Sim::new();
    let config = Config::default();
    // 1 is the root of KEY; 2 knows it, 8 only knows 2
    for id in [1, 2, 8] {
        sim.spawn(id, &config);
    }
    sim.knows(1, &[2]);
    sim.knows(2, &[1]);
    sim.event(8, KiraEvent::Disconnected);
    // 4 datagrams of two pairs each
    let value = vec![7; config.max_value_size];
    for id in 0..8 {
        sim.put(
            8,
            KEY,
            EntryType::Dictionary,
            identifier(&id.to_string()),
            &value,
        )
        .unwrap();
    }
    sim.event(
        8,
        KiraEvent::Connected(Node {
            id: NodeId::from(8),
            address: address(8),
            key_ip_prefix: None,
            bucket_size: sim.bucket_size,
        }),
    );

    let sent = sim.sent_by(2);
    sim.knows(8, &[2]);
    sim.knows(2, &[8]);
    sim.advance(Duration::from_secs(5));
    assert_eq!(sim.dump(1)[0].elements.len(), 8);
    // 4 acknowledgements to 8, one forwarded digest to 1 and the 4 Pulled responses
    assert_eq!(sim.sent_by(2) - sent, 4 + 1 + 4);
}

// ---------------------------------------------------------------------------
// Section 12.4: re-replication
// ---------------------------------------------------------------------------

#[test]
fn re_replication_repairs_a_replica() {
    let mut sim = Sim::new();
    // well below the lifetime of the entry
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(60),
        ..Config::default()
    };
    sim.mesh(&[1, 2, 3, 4, 5, 6], &config);
    sim.put(6, KEY, EntryType::Single, None, b"v").unwrap();

    // replica 3 restarts empty; the others keep it as contact, so no seeding
    sim.spawn(3, &config);
    sim.knows(3, &[1, 2, 4, 5, 6]);
    assert!(!sim.holds(3, KEY));

    let sent = sim.sent();
    sim.advance(config.restore_interval * 2);
    assert!(sim.holds(3, KEY));
    // digests suppress each other: far fewer than every replica restoring every round
    assert!(sim.sent() - sent < 30, "{}", sim.sent() - sent);
}

/// An acknowledged sync counts as the last sync of the entry once it is acknowledged, not
/// when it is sent: a failed seeding doesn't suppress re-replication.
#[test]
fn acknowledged_syncs_suppress_re_replication_once_acknowledged() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    for id in [1, 2, 3] {
        sim.spawn(id, &config);
    }
    // 1 is the root of KEY
    sim.put(1, KEY, EntryType::Single, None, b"v").unwrap();
    let synced = |sim: &Sim| {
        let dht = &sim.nodes[&address(1)];
        dht.store
            .synced_within(&NodeId::from(KEY), config.restore_interval, sim.now)
    };
    assert!(!synced(&sim));

    // the seeding of 3 fails, within the lifetime of the entry
    sim.set_down(3, true);
    sim.knows(1, &[3]);
    sim.advance(Duration::from_secs(300));
    assert!(!synced(&sim));

    // the seeding of 2 is acknowledged, after the churn delay
    sim.knows(1, &[2]);
    sim.advance(Duration::from_secs(120));
    assert!(sim.holds(2, KEY));
    assert!(synced(&sim));
}

// ---------------------------------------------------------------------------
// Section 13: draining and handover
// ---------------------------------------------------------------------------

/// A node that received an entry without being root or replica of its key, e.g. by a
/// seeding from a node that didn't know the root, keeps it until the root confirmed to
/// hold it.
#[test]
fn received_entries_of_no_replica_drain_to_the_root() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        collect_interval: Duration::from_secs(60),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    // 1 is the root of KEY; 16 knows it, but 17, 18 and 19 are its closest contacts
    for id in [1, 16, 17, 18, 19, 32] {
        sim.spawn(id, &config);
    }
    sim.knows(16, &[1, 17, 18, 19]);
    // 1 can't be reached while 16 receives the entry
    sim.set_down(1, true);
    sim.event(32, KiraEvent::Disconnected);
    sim.put(32, KEY, EntryType::Single, None, b"v").unwrap();
    sim.event(
        32,
        KiraEvent::Connected(Node {
            id: NodeId::from(32),
            address: address(32),
            key_ip_prefix: None,
            bucket_size: sim.bucket_size,
        }),
    );
    // 32 seeds the entry at 16, which it takes for the new root; 16 drains it on
    // receipt, it never was root or replica
    sim.knows(32, &[16]);
    sim.wait_churn_delay();
    assert!(sim.holds(16, KEY));
    assert_eq!(sim.dump(16)[0].role, api::Role::Draining);
    sim.set_down(1, false);
    assert!(!sim.holds(1, KEY));

    // instead of forwarding it, 16 drains the entry to 1 a few seconds later, before
    // any collect, and deletes it with a collect after 1 confirmed to hold it
    sim.advance(Duration::from_secs(10));
    assert!(sim.holds(1, KEY));
    assert_eq!(sim.dump(16)[0].role, api::Role::Dislodged);
    sim.advance(Duration::from_secs(300));
    assert!(!sim.holds(16, KEY));
}

/// A node that is no replica never deletes an entry the closest node didn't confirm: it
/// drains, repeating the handover to the closest contact only, until confirmed or until the
/// entry expires.
#[test]
fn draining_entries_are_kept_until_confirmed() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(20),
        collect_interval: Duration::from_secs(60),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    // the DHT module of 1 isn't running: no handover is acknowledged
    rejoin_128(&mut sim, &config);
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);

    // through collects and the fallback rounds, which only reach 1
    sim.advance(Duration::from_secs(300));
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);
    assert!(!sim.holds(129, KEY) && !sim.holds(130, KEY));
    // the entry expires after 600 s, which ends the draining
    sim.advance(Duration::from_secs(400));
    assert!(!sim.holds(128, KEY));
}

/// The new root that lacks a draining entry pulls it and only then acknowledges the
/// digest, which ends the draining; with the Pull lost, it isn't confirmed.
#[test]
fn draining_ends_once_the_new_root_pulled_the_entry() {
    let mut sim = Sim::new();
    failed_handover_from_128(&mut sim);
    assert!(!sim.holds(1, KEY));

    // the digests leave 128, then 128 is cut off: the Pulls of 1, 129 and 130 get lost
    sim.handover(128, KEY);
    sim.set_down(128, true);
    sim.settle();
    sim.set_down(128, false);
    assert!(!sim.holds(1, KEY));
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);

    sim.handover(128, KEY);
    sim.settle();
    assert!(sim.holds(1, KEY));
    // 1 isn't among the 3 closest contacts of 128
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);
}

/// The new root that already holds a draining entry acknowledges the digest right away,
/// without pulling.
#[test]
fn draining_ends_at_once_if_the_new_root_holds_the_entry() {
    let mut sim = Sim::new();
    failed_handover_from_128(&mut sim);
    // 1 gets the entry by a sync that isn't the handover
    let dht = sim.nodes.get_mut(&address(128)).expect("running");
    dht.sync_acknowledged(address(1), NodeId::from(KEY), SyncReason::Seeding);
    sim.take_outputs(address(128));
    sim.settle();
    assert!(sim.holds(1, KEY));
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);

    let sent = sim.sent_by(1);
    sim.handover(128, KEY);
    sim.settle();
    // the acknowledgement only
    assert_eq!(sim.sent_by(1) - sent, 1);
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);
}

/// A draining node that becomes root again, as the closer contacts vanished, keeps the
/// entry as root.
#[test]
fn draining_entries_return_to_root() {
    let mut sim = Sim::new();
    failed_handover_from_128(&mut sim);
    sim.event(128, KiraEvent::Contact(ContactEvent::Invalid(contact(1))));
    assert_eq!(sim.dump(128)[0].role, api::Role::Root);
    // a later collect keeps it
    sim.advance(Duration::from_secs(200));
    assert_eq!(sim.dump(128)[0].role, api::Role::Root);
}

/// Only the acknowledgement of the latest handover confirms a draining: a late one of an
/// earlier handover may lack values obtained since.
#[test]
fn only_the_latest_handover_confirms() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    sim.spawn(1, &config);
    sim.set_down(1, true);
    rejoin_128(&mut sim, &config);
    sim.advance(Duration::from_secs(10));
    let dht = sim.nodes.get_mut(&address(128)).expect("running");
    let earlier = dht.handovers;
    dht.handover(NodeId::from(KEY));
    let latest = dht.handovers;
    assert_ne!(earlier, latest);

    dht.confirmed(NodeId::from(KEY), address(1), earlier);
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);
    let dht = sim.nodes.get_mut(&address(128)).expect("running");
    // only the target of the latest handover confirms it
    dht.confirmed(NodeId::from(KEY), address(129), latest);
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);
    let dht = sim.nodes.get_mut(&address(128)).expect("running");
    dht.confirmed(NodeId::from(KEY), address(1), latest);
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);
}

/// A root that is no replica anymore after a closer contact appeared hands the entry over
/// with its values: the new root takes them without pulling.
#[test]
fn handover_of_a_former_root_carries_the_values() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    sim.mesh(&[129, 130, 131], &config);
    sim.spawn(128, &config);
    sim.knows(128, &[129, 130, 131]);
    sim.put(128, KEY, EntryType::Single, None, b"v").unwrap();
    assert_eq!(sim.dump(128)[0].role, api::Role::Root);

    // 1 appears while down; it isn't among the 3 closest contacts of 128 (129, 130, 131)
    sim.spawn(1, &config);
    sim.set_down(1, true);
    sim.knows(128, &[1]);
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);
    sim.advance(Duration::from_secs(200));
    sim.set_down(1, false);

    let sent = sim.sent_by(1);
    sim.handover(128, KEY);
    sim.settle();
    assert!(sim.holds(1, KEY));
    // the acknowledgement only, no Pull
    assert_eq!(sim.sent_by(1) - sent, 1);
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);
}

/// A node draining an entry it is no replica of keeps it as replica when it becomes one
/// again.
#[test]
fn dislodged_entries_drain_back_to_replica() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        collect_interval: Duration::from_secs(60),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    // 16 holds KEY as replica while it only knows 1, the root
    for id in [1, 16] {
        sim.spawn(id, &config);
    }
    sim.knows(1, &[16]);
    sim.knows(16, &[1]);
    sim.converge();
    sim.put(16, KEY, EntryType::Single, None, b"v").unwrap();
    assert_eq!(sim.dump(16)[0].role, api::Role::Replica);

    // 16 learns closer contacts of its own and isn't a replica anymore; 1 is unreachable,
    // so the draining isn't confirmed
    sim.set_down(1, true);
    for id in [17, 18, 19] {
        sim.spawn(id, &config);
    }
    sim.knows(16, &[17, 18, 19]);
    assert_eq!(sim.dump(16)[0].role, api::Role::Draining);
    sim.advance(Duration::from_secs(200));
    assert_eq!(sim.dump(16)[0].role, api::Role::Draining);

    // they vanish: 16 is a replica again
    for id in [17, 18, 19] {
        sim.event(16, KiraEvent::Contact(ContactEvent::Invalid(contact(id))));
    }
    assert_eq!(sim.dump(16)[0].role, api::Role::Replica);
    sim.advance(Duration::from_secs(200));
    assert_eq!(sim.dump(16)[0].role, api::Role::Replica);
}

/// A dislodged entry that takes newer values drains again before it is dislodged, as they
/// are newer than what the closest node confirmed; values it holds already change nothing.
#[test]
fn dislodged_entries_drain_again_on_newer_values() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        collect_interval: Duration::from_secs(3600),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    sim.spawn(1, &config);
    rejoin_128(&mut sim, &config);
    sim.advance(Duration::from_secs(10));
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);

    // 1 syncs the confirmed revision at 128
    sim.knows(1, &[128]);
    let dht = sim.nodes.get_mut(&address(1)).expect("running");
    dht.handle_timeout(sim.now);
    dht.sync_acknowledged(address(128), NodeId::from(KEY), SyncReason::Seeding);
    sim.take_outputs(address(1));
    sim.settle();
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);

    // the root replicates a newer revision to 128
    sim.put(128, KEY, EntryType::Single, None, b"b").unwrap();
    sim.wait_for(|sim| sim.dump(128)[0].role == api::Role::Draining);
    sim.advance(Duration::from_secs(10));
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);
}

// ---------------------------------------------------------------------------
// Section 15: expiry and dislodgement
// ---------------------------------------------------------------------------

/// A node that isn't a replica of a key anymore deletes its entry once the closest node
/// it knows confirmed to hold it, and syncs it nowhere else.
#[test]
fn dislodged_entries_are_deleted_once_the_closest_node_holds_them() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        restore_interval: Duration::from_secs(3600),
        collect_interval: Duration::from_secs(60),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    sim.spawn(1, &config);
    rejoin_128(&mut sim, &config);
    sim.wait_for(|sim| sim.holds(1, KEY));
    // 1 holds the entry by the seeding while 128 still knew only 1; it isn't among the 3 closest
    // contacts of 128 now, so 128 drains the entry again before it is dislodged
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);

    let sent = sim.sent_by(128);
    sim.advance(Duration::from_secs(10));
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);
    sim.advance(Duration::from_secs(290));
    assert!(!sim.holds(128, KEY));
    for neighbor in [129, 130, 131] {
        assert!(!sim.holds(neighbor, KEY));
    }
    // the acknowledged digest to 1
    assert_eq!(sim.sent_by(128) - sent, 1);
}

/// A dislodged entry may be outdated, so the node forwards Fetches instead of answering
/// them with it.
#[test]
fn dislodged_entries_answer_no_fetches() {
    let mut sim = Sim::new();
    let config = Config {
        redundancy: Some(3),
        ..Config::default()
    };
    // the root is beyond the neighborhood of the draining node
    sim.bucket_size = 1;
    sim.mesh(&[1, 2, 3, 129, 130, 131], &config);
    sim.put(3, KEY, EntryType::Single, None, b"net").unwrap();

    // another owner stores the key while disconnected
    sim.spawn(128, &config);
    sim.event(128, KiraEvent::Disconnected);
    sim.put(128, KEY, EntryType::Single, None, b"own").unwrap();

    sim.event(
        128,
        KiraEvent::Connected(Node {
            id: NodeId::from(128),
            address: address(128),
            key_ip_prefix: None,
            bucket_size: sim.bucket_size,
        }),
    );
    // the replicas 1, 2 and 3 reject its sync: the entry has another owner
    sim.knows(128, &[1, 2, 3, 129, 130, 131]);
    // 200 reaches the key via 128
    sim.spawn(200, &config);
    sim.knows(200, &[128]);

    // 1 isn't among the 3 closest contacts of 128 (129, 130 and 131): it drains the
    // entry until 1 confirmed to hold the key, then it is dislodged
    assert_eq!(sim.dump(128)[0].role, api::Role::Draining);
    assert_eq!(sim.values(128, KEY), Ok(vec![b"net".to_vec()]));
    sim.advance(Duration::from_secs(10));
    assert_eq!(sim.dump(128)[0].role, api::Role::Dislodged);
    assert!(sim.holds(128, KEY));
    assert_eq!(sim.values(128, KEY), Ok(vec![b"net".to_vec()]));
    assert_eq!(sim.values(200, KEY), Ok(vec![b"net".to_vec()]));
}

#[test]
fn entries_expire_everywhere() {
    let mut sim = Sim::new();
    let config = config3();
    sim.mesh(&[1, 2, 3, 4], &config);
    sim.put(4, KEY, EntryType::Single, None, b"v").unwrap();

    // granted 600 s; syncs and reads don't extend it
    sim.advance(Duration::from_secs(300));
    assert_eq!(sim.values(4, KEY), Ok(vec![b"v".to_vec()]));
    sim.advance(Duration::from_secs(301));
    assert_eq!(sim.values(4, KEY), Err(api::Error::NotFound));
    sim.advance(config.collect_interval * 2);
    for id in 1..=4 {
        assert!(!sim.holds(id, KEY));
    }
}
