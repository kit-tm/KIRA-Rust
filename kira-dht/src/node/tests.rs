//! Clusters of DHT cores on an in-memory network.

use std::{
    net::Ipv6Addr,
    time::Duration,
};

use kira_northbound::client::Contact;
use kira_r2kad::domain::NodeId;
use tokio::sync::mpsc;

use super::*;
use crate::{
    api::{
        self,
        DhtRequest,
        DhtSender,
    },
    rpc::{
        Bytes,
        Millis,
        WireEntryType,
        WireSelector,
        WireStoreMode,
    },
    token::Token,
    transport::testing::Network,
};

/// The address of the node `id`.
pub(super) fn address(id: u128) -> Ipv6Addr {
    Ipv6Addr::from_bits(0xfc00 << 112 | id)
}

fn contact(id: u128) -> Contact {
    Contact {
        id: NodeId::from(id),
        address: address(id),
        valid: true,
        path: vec![NodeId::from(id)],
    }
}

/// A DHT core running on the [Network].
///
/// Exposes API interface of the DHT for testing.
/// [Client] can be used to inject custom requests into the [Network].
pub(super) struct TestNode {
    pub id: u128,
    /// The core runs as long as it's held.
    pub requests: DhtSender,
    pub kira: mpsc::UnboundedSender<KiraEvent>,
}

impl TestNode {
    /// Starts the core `id` on `network`
    ///
    /// It's connected to kirad without contacts.
    pub fn spawn(network: &Network, id: u128, config: Config) -> Self {
        Self::spawn_with(network, id, config, Secret::random())
    }

    /// Starts the core `id` with the token secret `secret`.
    pub fn spawn_with(network: &Network, id: u128, config: Config, secret: Secret) -> Self {
        let (link, mut datagrams) = network.attach(address(id));
        let (requests, core_requests) = api::channel();
        let (kira, mut kira_events) = mpsc::unbounded_channel();
        let dht = Dht::new(config, secret, link);
        tokio::task::spawn_local(dht.run(
            core_requests,
            futures::stream::poll_fn(move |cx| datagrams.poll_recv(cx)),
            futures::stream::poll_fn(move |cx| kira_events.poll_recv(cx)),
        ));
        let node = Self { id, requests, kira };
        node.event(KiraEvent::Connected(Node {
            id: NodeId::from(id),
            address: address(id),
        }));
        node
    }

    pub fn event(&self, event: KiraEvent) {
        self.kira.send(event).unwrap();
    }

    /// Adds valid contacts.
    pub fn knows(&self, ids: &[u128]) {
        for id in ids {
            self.event(KiraEvent::Contact(ContactEvent::Valid(contact(*id))));
        }
    }
}

// API methods (see Client for sending raw requests to the network)
impl TestNode {
    pub async fn put(
        &self,
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
        value: &[u8],
    ) -> Result<Duration, api::Error> {
        self.put_with(key, entry_type, selector, value, false).await
    }

    pub async fn put_with(
        &self,
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
        value: &[u8],
        keep_alive: bool,
    ) -> Result<Duration, api::Error> {
        let (responder, response) = tokio::sync::oneshot::channel();
        let put = api::Put {
            key: NodeId::from(key),
            entry_type,
            selector,
            value: value.to_vec(),
            lifetime: Some(Duration::from_secs(600)),
            keep_alive,
        };
        self.requests
            .send(DhtRequest::Put { put, responder })
            .await
            .unwrap();
        response.await.unwrap()
    }

    pub async fn get(
        &self,
        key: u128,
        selector: Option<api::Selector>,
    ) -> Result<api::Entry, api::Error> {
        let (responder, response) = tokio::sync::oneshot::channel();
        self.requests
            .send(DhtRequest::Get {
                get: api::Get {
                    key: NodeId::from(key),
                    entry_type: None,
                    selector,
                },
                responder,
            })
            .await
            .unwrap();
        response.await.unwrap()
    }

    /// The values of the entry `key`, or the error.
    pub async fn values(&self, key: u128) -> Result<Vec<Vec<u8>>, api::Error> {
        let entry = self.get(key, None).await?;
        Ok(entry
            .elements
            .into_iter()
            .map(|element| element.value)
            .collect())
    }

    pub async fn stat(
        &self,
        key: u128,
        selector: Option<api::Selector>,
    ) -> Result<api::Metadata, api::Error> {
        let (responder, response) = tokio::sync::oneshot::channel();
        self.requests
            .send(DhtRequest::Stat {
                stat: api::Stat {
                    key: NodeId::from(key),
                    entry_type: None,
                    selector,
                },
                responder,
            })
            .await
            .unwrap();
        response.await.unwrap()
    }

    pub async fn delete(
        &self,
        key: u128,
        entry_type: EntryType,
        selector: Option<api::Selector>,
    ) -> Result<Duration, api::Error> {
        let (responder, response) = tokio::sync::oneshot::channel();
        self.requests
            .send(DhtRequest::Delete {
                delete: api::Delete {
                    key: NodeId::from(key),
                    entry_type,
                    selector,
                },
                responder,
            })
            .await
            .unwrap();
        response.await.unwrap()
    }

    pub async fn dump(&self) -> Vec<api::LocalEntry> {
        let (responder, response) = tokio::sync::oneshot::channel();
        self.requests
            .send(DhtRequest::DumpLocal { responder })
            .await
            .unwrap();
        response.await.unwrap().unwrap()
    }

    /// Whether the entry `key` is stored on this node.
    pub async fn holds(&self, key: u128) -> bool {
        self.dump()
            .await
            .iter()
            .any(|entry| entry.key == NodeId::from(key))
    }
}

/// Nodes that all know each other.
pub(super) fn mesh(network: &Network, ids: &[u128], config: &Config) -> Vec<TestNode> {
    let nodes: Vec<TestNode> = ids
        .iter()
        .map(|id| TestNode::spawn(network, *id, config.clone()))
        .collect();
    for node in &nodes {
        let others: Vec<u128> = ids.iter().copied().filter(|id| *id != node.id).collect();
        node.knows(&others);
    }
    nodes
}

fn identifier(id: &str) -> Option<api::Selector> {
    Some(api::Selector::Identifier(id.to_string()))
}

/// Lets the cores process everything sent so far.
pub(super) async fn settle() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

/// Runs `test` on a local task set, as the cores aren't `Send`.
pub(super) async fn local(test: impl Future<Output = ()>) {
    tokio::task::LocalSet::new().run_until(test).await;
}

/// Inject custom requests into the [Network] and receives their responses.
struct Client {
    transport: Rc<Transport>,
    origin: Origin,
}

impl Client {
    const ID: u128 = 0xff;

    fn attach(network: &Network) -> Self {
        let (link, mut datagrams) = network.attach(address(Self::ID));
        let transport = Rc::new(Transport::new(link, Duration::from_secs(5)));
        let receiver = transport.clone();
        tokio::task::spawn_local(async move {
            while let Some(datagram) = datagrams.recv().await {
                receiver.receive(&datagram);
            }
        });
        Self {
            transport,
            origin: Origin {
                id: NodeId::from(Self::ID),
                address: address(Self::ID),
            },
        }
    }

    async fn store(&self, via: u128, key: u128, revision: u64, mode: WireStoreMode) -> Body {
        let request = Body::Store(StoreReq {
            origin: self.origin,
            hops: 0,
            key: NodeId::from(key),
            entry_type: WireEntryType::Single,
            selector: WireSelector::None,
            revision,
            lifetime: Millis(60_000),
            token: Token([1; 32]),
            mode,
        });
        self.transport.request(address(via), request).await.unwrap()
    }

    async fn fetch(&self, via: u128, key: u128) -> Result<Body, crate::transport::RpcFailure> {
        let request = Body::Fetch(FetchReq {
            origin: self.origin,
            hops: 0,
            key: NodeId::from(key),
            entry_type: WireOption(None),
            selector: WireSelector::None,
            mode: FetchMode::Values,
        });
        self.transport.request(address(via), request).await
    }
}

fn value(body: Body) -> Vec<u8> {
    match body {
        Body::Values(values) => values.elements.0[0].value.0.clone(),
        other => panic!("expected values, got {other:?}"),
    }
}

const KEY: u128 = 0;

/// The chain 8 -> 2 -> 1 towards [KEY]: 1 is the root, 2 a replica (k = 2).
fn chain(network: &Network, config: Config) -> [TestNode; 3] {
    let config = Config {
        redundancy: 2,
        ..config
    };
    let a = TestNode::spawn(network, 8, config.clone());
    let b = TestNode::spawn(network, 2, config.clone());
    let c = TestNode::spawn(network, 1, config);
    a.knows(&[2]);
    b.knows(&[8, 1]);
    c.knows(&[2]);
    [a, b, c]
}

#[tokio::test(start_paused = true)]
async fn store_is_routed_to_root_and_replicated() {
    local(async {
        let network = Network::default();
        let [_a, _b, _c] = chain(&network, Config::default());
        let client = Client::attach(&network);
        settle().await;

        let sent_by_root = network.sent_by(address(1));
        let response = client
            .store(8, KEY, 1, WireStoreMode::Write(Bytes(b"v".to_vec())))
            .await;
        assert_eq!(
            response,
            Body::Stored(StoreRsp {
                created: true,
                lifetime: Millis(60_000),
            })
        );
        settle().await;
        // the response and one direct store to the other replica, no digest round trip
        assert_eq!(network.sent_by(address(1)) - sent_by_root, 2);

        // the root replicated to 2, which answers fetches on the path (DHT-6)
        assert_eq!(value(client.fetch(2, KEY).await.unwrap()), b"v");
        network.set_down(address(1), true);
        assert_eq!(value(client.fetch(8, KEY).await.unwrap()), b"v");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn root_answers_not_found_and_errors() {
    local(async {
        let network = Network::default();
        let [_a, _b, _c] = chain(&network, Config::default());
        let client = Client::attach(&network);
        settle().await;

        assert_eq!(
            client.fetch(8, KEY).await,
            Ok(Body::Error(RpcError::NotFound))
        );
        client
            .store(8, KEY, 5, WireStoreMode::Write(Bytes(b"v".to_vec())))
            .await;
        assert_eq!(
            client.store(8, KEY, 4, WireStoreMode::Refresh).await,
            Body::Error(RpcError::Outdated { revision: 5 })
        );
        assert_eq!(
            client.store(8, KEY, 6, WireStoreMode::Delete).await,
            Body::Stored(StoreRsp {
                created: false,
                lifetime: Millis(60_000),
            })
        );
        settle().await;
        // the tombstone reached the replica, which answers NotFound on the path
        network.set_down(address(1), true);
        assert_eq!(
            client.fetch(8, KEY).await,
            Ok(Body::Error(RpcError::NotFound))
        );
    })
    .await;
}

/// A replica on the path answers from its live entry, the whole Single, Array or
/// Dictionary, even if the selected element is missing: it eventually holds the state of
/// the root (DHT-11), so lookups of missing elements are spread across the replicas
/// (DHT-6).
#[tokio::test(start_paused = true)]
async fn replicas_answer_missing_elements_of_their_entries() {
    local(async {
        let network = Network::default();
        let [a, _b, _c] = chain(&network, Config::default());
        settle().await;
        // the root of both keys is 1, 2 is a replica on the path from 8
        const ARRAY: u128 = 1;
        let index = |i| Some(api::Selector::Index(i));
        a.put(KEY, EntryType::Dictionary, identifier("x"), b"1")
            .await
            .unwrap();
        a.put(ARRAY, EntryType::Array, index(0), b"1")
            .await
            .unwrap();
        settle().await;

        let sent_by_root = network.sent_by(address(1));
        assert_eq!(a.get(KEY, identifier("z")).await, Err(api::Error::NotFound));
        assert_eq!(a.get(ARRAY, index(5)).await, Err(api::Error::NotFound));
        assert_eq!(network.sent_by(address(1)), sent_by_root);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn hop_limit_stops_routing() {
    local(async {
        let network = Network::default();
        let [_a, _b, _c] = chain(
            &network,
            Config {
                max_hops: 1,
                ..Config::default()
            },
        );
        let client = Client::attach(&network);
        settle().await;

        // 8 forwards (hop 1), 2 must not forward again
        assert_eq!(
            client.fetch(8, KEY).await,
            Ok(Body::Error(RpcError::HopLimit))
        );
        // 2 is one hop closer
        assert_eq!(
            client.fetch(2, KEY).await,
            Ok(Body::Error(RpcError::NotFound))
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn disconnected_node_drops_routed_requests() {
    local(async {
        let network = Network::default();
        let [a, _b, _c] = chain(&network, Config::default());
        let client = Client::attach(&network);
        a.event(KiraEvent::Disconnected);
        settle().await;
        assert_eq!(
            client.fetch(8, KEY).await,
            Err(crate::transport::RpcFailure::Timeout)
        );

        // reconnected, it relearns its contacts
        a.event(KiraEvent::Connected(Node {
            id: NodeId::from(8),
            address: address(8),
        }));
        a.knows(&[2]);
        settle().await;
        assert_eq!(
            client.fetch(8, KEY).await,
            Ok(Body::Error(RpcError::NotFound))
        );
    })
    .await;
}

#[test]
fn restores_are_chunked() {
    let unit = |size| WireUnit {
        key: WireOption(None),
        revision: 1,
        exists: true,
        remaining: Millis(1000),
        token: Token([0; 32]),
        value: WireOption(Some(WireUnitValue::Bytes(Bytes(vec![0; size])))),
    };
    assert_eq!(chunks(Vec::new()).len(), 0);
    assert_eq!(chunks(vec![unit(10); 3]).len(), 1);
    let sizes: Vec<usize> = chunks(vec![unit(20_000); 5]).iter().map(Vec::len).collect();
    assert_eq!(sizes, vec![2, 2, 1]);
    // every chunk fits into a datagram
    for chunk in chunks(vec![unit(16 * 1024); 7]) {
        let message = Message::new(
            1,
            Body::Restore(RestoreReq {
                origin: Origin {
                    id: NodeId::from(1),
                    address: address(1),
                },
                key: NodeId::from(1),
                entry_type: WireEntryType::Single,
                acknowledge: true,
                units: List(chunk),
            }),
        );
        assert!(message.encode().unwrap().len() <= crate::rpc::MAX_DATAGRAM);
    }
}

/// 6 nodes, k = 3; [KEY] is closest to 1, 2 and 3.
fn six(network: &Network) -> Vec<TestNode> {
    mesh(
        network,
        &[1, 2, 3, 4, 5, 6],
        &Config {
            redundancy: 3,
            ..Config::default()
        },
    )
}

#[tokio::test(start_paused = true)]
async fn put_and_get_across_nodes() {
    local(async {
        let network = Network::default();
        let nodes = six(&network);
        settle().await;

        let granted = nodes[5]
            .put(KEY, EntryType::Single, None, b"hello")
            .await
            .unwrap();
        assert_eq!(granted, Duration::from_secs(600));
        settle().await;
        for node in &nodes {
            assert_eq!(node.values(KEY).await, Ok(vec![b"hello".to_vec()]));
        }
        // stored at the root and its k closest contacts to the key only
        let mut holders = Vec::new();
        for node in &nodes {
            if node.holds(KEY).await {
                holders.push(node.id);
            }
        }
        assert_eq!(holders, vec![1, 2, 3, 4]);
        assert_eq!(nodes[0].dump().await[0].role, api::Role::Root);
        assert_eq!(nodes[1].dump().await[0].role, api::Role::Replica);

        let stat = nodes[5].stat(KEY, None).await.unwrap();
        assert!(stat.owned && stat.exists);
        assert_eq!(stat.entry_type, EntryType::Single);
        assert!(!nodes[3].stat(KEY, None).await.unwrap().owned);
        assert_eq!(nodes[3].values(9).await, Err(api::Error::NotFound));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn only_the_owner_changes_an_entry() {
    local(async {
        let network = Network::default();
        let nodes = six(&network);
        settle().await;
        let (owner, other) = (&nodes[4], &nodes[5]);

        owner.put(KEY, EntryType::Single, None, b"a").await.unwrap();
        assert_eq!(
            other.put(KEY, EntryType::Single, None, b"b").await,
            Err(api::Error::PermissionDenied)
        );
        assert_eq!(
            other.delete(KEY, EntryType::Single, None).await,
            Err(api::Error::PermissionDenied)
        );
        assert_eq!(
            other
                .put(KEY, EntryType::Array, Some(api::Selector::Index(0)), b"b")
                .await,
            Err(api::Error::Unsupported)
        );

        let granted = owner.put(KEY, EntryType::Single, None, b"c").await.unwrap();
        // the tombstone expires with the entry (DHT-5)
        let tombstone = owner.delete(KEY, EntryType::Single, None).await.unwrap();
        assert!(Duration::ZERO < tombstone && tombstone <= granted);
        settle().await;
        assert_eq!(other.values(KEY).await, Err(api::Error::NotFound));
        // the tombstone keeps the key until it expires (APP-5)
        assert_eq!(
            other.put(KEY, EntryType::Single, None, b"d").await,
            Err(api::Error::PermissionDenied)
        );
        owner.put(KEY, EntryType::Single, None, b"e").await.unwrap();
        assert_eq!(other.values(KEY).await, Ok(vec![b"e".to_vec()]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn calls_take_effect_in_call_order() {
    local(async {
        let network = Network::default();
        let nodes = six(&network);
        settle().await;
        let owner = &nodes[5];

        let (a, b, c) = tokio::join!(
            owner.put(KEY, EntryType::Single, None, b"1"),
            owner.put(KEY, EntryType::Single, None, b"2"),
            owner.put(KEY, EntryType::Single, None, b"3"),
        );
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        assert_eq!(nodes[0].values(KEY).await, Ok(vec![b"3".to_vec()]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn owner_relearns_its_revision_after_a_restart() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let mut nodes = mesh(&network, &[1, 2, 3, 4, 5], &config);
        let secret = Secret::random();
        let owner = TestNode::spawn_with(&network, 6, config.clone(), secret.clone());
        owner.knows(&[1, 2, 3, 4, 5]);
        for node in &mut nodes {
            node.knows(&[6]);
        }
        settle().await;
        for value in [b"a", b"b", b"c"] {
            owner
                .put(KEY, EntryType::Single, None, value)
                .await
                .unwrap();
        }

        // restarted with the same secret but without revisions
        drop(owner);
        let owner = TestNode::spawn_with(&network, 6, config, secret);
        owner.knows(&[1, 2, 3, 4, 5]);
        settle().await;
        owner.put(KEY, EntryType::Single, None, b"d").await.unwrap();
        assert_eq!(nodes[0].values(KEY).await, Ok(vec![b"d".to_vec()]));
        owner.delete(KEY, EntryType::Single, None).await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn dictionaries_and_arrays() {
    local(async {
        let network = Network::default();
        let nodes = six(&network);
        settle().await;
        let (alice, bob, reader) = (&nodes[3], &nodes[4], &nodes[5]);

        alice
            .put(KEY, EntryType::Dictionary, identifier("a"), b"1")
            .await
            .unwrap();
        bob.put(KEY, EntryType::Dictionary, identifier("b"), b"2")
            .await
            .unwrap();
        assert_eq!(
            bob.put(KEY, EntryType::Dictionary, identifier("a"), b"x")
                .await,
            Err(api::Error::PermissionDenied)
        );
        assert_eq!(
            reader.values(KEY).await,
            Ok(vec![b"1".to_vec(), b"2".to_vec()])
        );
        let pair = reader.get(KEY, identifier("b")).await.unwrap();
        assert_eq!(pair.elements[0].selector, identifier("b"));
        let stat = bob.stat(KEY, identifier("b")).await.unwrap();
        assert!(stat.owned && stat.element.is_some_and(|element| element.exists));

        // deleting the whole dictionary deletes only the own pairs
        alice
            .delete(KEY, EntryType::Dictionary, None)
            .await
            .unwrap();
        assert_eq!(reader.values(KEY).await, Ok(vec![b"2".to_vec()]));

        let index = |i| Some(api::Selector::Index(i));
        alice
            .put(7, EntryType::Array, index(2), b"x")
            .await
            .unwrap();
        alice
            .put(7, EntryType::Array, index(0), b"y")
            .await
            .unwrap();
        assert_eq!(
            reader.values(7).await,
            Ok(vec![b"y".to_vec(), b"x".to_vec()])
        );
        alice.delete(7, EntryType::Array, index(0)).await.unwrap();
        assert_eq!(reader.values(7).await, Ok(vec![b"x".to_vec()]));
    })
    .await;
}

/// Without contacts or kirad, a node is the root of every key for its own operations
/// (DHT-21).
#[tokio::test(start_paused = true)]
async fn isolated_node_is_root_of_every_key() {
    local(async {
        let network = Network::default();
        let lonely = TestNode::spawn(&network, 1, Config::default());
        settle().await;
        lonely
            .put(KEY, EntryType::Single, None, b"a")
            .await
            .unwrap();
        assert_eq!(lonely.values(KEY).await, Ok(vec![b"a".to_vec()]));
        let dump = lonely.dump().await;
        assert_eq!(dump.len(), 1);
        assert_eq!(dump[0].role, api::Role::Root);

        lonely.event(KiraEvent::Disconnected);
        assert_eq!(lonely.values(KEY).await, Ok(vec![b"a".to_vec()]));
        lonely.put(7, EntryType::Single, None, b"b").await.unwrap();
        assert_eq!(lonely.values(7).await, Ok(vec![b"b".to_vec()]));
        lonely.delete(KEY, EntryType::Single, None).await.unwrap();
        assert_eq!(lonely.values(KEY).await, Err(api::Error::NotFound));
        assert!(
            lonely
                .dump()
                .await
                .iter()
                .all(|entry| entry.role == api::Role::Root)
        );
    })
    .await;
}

/// An entry stored while disconnected reaches its root once the node reconnects
/// (DHT-13, DHT-21).
#[tokio::test(start_paused = true)]
async fn entries_stored_while_disconnected_reach_the_root() {
    local(async {
        let network = Network::default();
        let nodes = six(&network);
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let late = TestNode::spawn(&network, 9, config);
        late.event(KiraEvent::Disconnected);
        settle().await;
        late.put(KEY, EntryType::Single, None, b"a").await.unwrap();
        assert_eq!(nodes[4].values(KEY).await, Err(api::Error::NotFound));

        late.event(KiraEvent::Connected(Node {
            id: NodeId::from(9),
            address: address(9),
        }));
        // 1 is the root of KEY and appears first
        late.knows(&[1, 2, 3, 4, 5, 6]);
        settle().await;
        settle().await;
        assert_eq!(nodes[4].values(KEY).await, Ok(vec![b"a".to_vec()]));
        // 1 is among the 3 closest contacts of 9 (1, 3 and 2), so 9 is a replica
        assert_eq!(late.dump().await[0].role, api::Role::Replica);
    })
    .await;
}

/// A node that isn't a replica of a key anymore never restores its entry and deletes it
/// with the next collect (DHT-17).
#[tokio::test(start_paused = true)]
async fn dislodged_entries_are_collected_without_restores() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            restore_interval: Duration::from_secs(20),
            // the first collect runs after 120 s at the earliest
            collect_interval: Duration::from_secs(240),
            ..Config::default()
        };
        let neighbors = mesh(&network, &[129, 130, 131], &config);
        let node = TestNode::spawn(&network, 128, config.clone());
        node.event(KiraEvent::Disconnected);
        settle().await;
        node.put(KEY, EntryType::Single, None, b"a").await.unwrap();

        node.event(KiraEvent::Connected(Node {
            id: NodeId::from(128),
            address: address(128),
        }));
        // 1 is the closest node to the key; it isn't attached, so the restore to it
        // (DHT-13) gets lost and this node stays the only holder
        node.knows(&[1, 129, 130, 131]);
        // the restore to 1 gives up
        advance(Duration::from_secs(30)).await;
        // 1 isn't among the 3 closest contacts of this node (129, 130 and 131)
        assert_eq!(node.dump().await[0].role, api::Role::Dislodged);

        let sent = network.sent_by(address(128));
        advance(config.restore_interval * 3).await;
        assert_eq!(network.sent_by(address(128)), sent);
        for neighbor in &neighbors {
            assert!(!neighbor.holds(KEY).await);
        }
        // kept until the next collect, which deletes it before it expires after 600 s
        assert!(node.holds(KEY).await);
        advance(Duration::from_secs(400)).await;
        assert!(!node.holds(KEY).await);
    })
    .await;
}

/// A dislodged entry may be outdated, so the node forwards Fetches instead of answering
/// them with it (DHT-6, DHT-17).
#[tokio::test(start_paused = true)]
async fn dislodged_entries_answer_no_fetches() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let nodes = mesh(&network, &[1, 2, 3, 129, 130, 131], &config);
        settle().await;
        nodes[2]
            .put(KEY, EntryType::Single, None, b"net")
            .await
            .unwrap();

        // another owner stores the key while disconnected
        let node = TestNode::spawn(&network, 128, config.clone());
        node.event(KiraEvent::Disconnected);
        settle().await;
        node.put(KEY, EntryType::Single, None, b"own")
            .await
            .unwrap();

        node.event(KiraEvent::Connected(Node {
            id: NodeId::from(128),
            address: address(128),
        }));
        // the replicas 1, 2 and 3 reject its restore: the entry has another owner
        node.knows(&[1, 2, 3, 129, 130, 131]);
        // 200 reaches the key via 128
        let far = TestNode::spawn(&network, 200, config);
        far.knows(&[128]);
        settle().await;
        settle().await;

        // 1 isn't among the 3 closest contacts of 128 (129, 130 and 131)
        assert_eq!(node.dump().await[0].role, api::Role::Dislodged);
        assert!(node.holds(KEY).await);
        assert_eq!(node.values(KEY).await, Ok(vec![b"net".to_vec()]));
        assert_eq!(far.values(KEY).await, Ok(vec![b"net".to_vec()]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn unreachable_root() {
    local(async {
        let network = Network::default();
        let nodes = six(&network);
        settle().await;
        network.set_down(address(1), true);
        assert_eq!(
            nodes[5].put(KEY, EntryType::Single, None, b"a").await,
            Err(api::Error::Timeout)
        );
        assert_eq!(
            nodes[5]
                .put(KEY, EntryType::Single, None, &[0; 20_000])
                .await,
            Err(api::Error::TooLarge)
        );
    })
    .await;
}

/// Advances the paused time by `duration`, letting all timers fire.
async fn advance(duration: Duration) {
    tokio::time::sleep(duration).await;
    settle().await;
}

#[tokio::test(start_paused = true)]
async fn entries_move_to_a_closer_new_node() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let nodes = mesh(&network, &[2, 3, 4, 5, 6], &config);
        settle().await;
        nodes[4]
            .put(KEY, EntryType::Single, None, b"v")
            .await
            .unwrap();
        settle().await;

        // 1 is closer than the root 2 and gets the entry from it (DHT-13)
        let new = TestNode::spawn(&network, 1, config.clone());
        new.knows(&[2, 3, 4, 5, 6]);
        for node in &nodes {
            node.knows(&[1]);
        }
        settle().await;
        assert!(new.holds(KEY).await);
        assert_eq!(new.dump().await[0].role, api::Role::Root);

        // 4 knows 3 nodes closer to the key now, but stays a replica: 1, the closest node
        // to the key, is among its 3 closest contacts (5, 6 and 1)
        advance(config.collect_interval * 2).await;
        assert_eq!(nodes[2].dump().await[0].role, api::Role::Replica);
        assert!(nodes[0].holds(KEY).await && nodes[1].holds(KEY).await);
        assert_eq!(nodes[4].values(KEY).await, Ok(vec![b"v".to_vec()]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn periodic_restores_repair_a_replica() {
    local(async {
        let network = Network::default();
        // well below the lifetime of the entry
        let config = Config {
            redundancy: 3,
            restore_interval: Duration::from_secs(60),
            ..Config::default()
        };
        let mut nodes = mesh(&network, &[1, 2, 3, 4, 5, 6], &config);
        settle().await;
        nodes[5]
            .put(KEY, EntryType::Single, None, b"v")
            .await
            .unwrap();
        settle().await;

        // replica 3 restarts empty; the others keep it as contact, so no proactive restore
        let restarted = TestNode::spawn(&network, 3, config.clone());
        restarted.knows(&[1, 2, 4, 5, 6]);
        nodes[2] = restarted;
        settle().await;
        assert!(!nodes[2].holds(KEY).await);

        let sent = network.sent();
        advance(config.restore_interval * 2).await;
        assert!(nodes[2].holds(KEY).await);
        // digests suppress each other: far fewer than every replica restoring every round
        assert!(network.sent() - sent < 30, "{}", network.sent() - sent);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn entries_expire_everywhere() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let nodes = mesh(&network, &[1, 2, 3, 4], &config);
        settle().await;
        nodes[3]
            .put(KEY, EntryType::Single, None, b"v")
            .await
            .unwrap();
        settle().await;

        // granted 600 s; restores and reads don't extend it
        advance(Duration::from_secs(300)).await;
        assert_eq!(nodes[3].values(KEY).await, Ok(vec![b"v".to_vec()]));
        advance(Duration::from_secs(301)).await;
        assert_eq!(nodes[3].values(KEY).await, Err(api::Error::NotFound));
        advance(config.collect_interval * 2).await;
        for node in &nodes {
            assert!(!node.holds(KEY).await);
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn keep_alive_outlives_the_granted_lifetime() {
    local(async {
        let network = Network::default();
        let nodes = six(&network);
        settle().await;
        let owner = &nodes[5];
        owner
            .put_with(KEY, EntryType::Single, None, b"kept", true)
            .await
            .unwrap();
        owner
            .put_with(7, EntryType::Single, None, b"not", false)
            .await
            .unwrap();

        // granted 600 s, refreshed at least every 300 s
        advance(Duration::from_secs(2000)).await;
        assert_eq!(nodes[0].values(KEY).await, Ok(vec![b"kept".to_vec()]));
        assert_eq!(nodes[0].values(7).await, Err(api::Error::NotFound));
        let lifetime = nodes[0].get(KEY, None).await.unwrap().elements[0].lifetime;
        assert!(lifetime > Duration::from_secs(300), "{lifetime:?}");

        // deleting stops it
        owner.delete(KEY, EntryType::Single, None).await.unwrap();
        advance(Duration::from_secs(2000)).await;
        assert_eq!(nodes[0].values(KEY).await, Err(api::Error::NotFound));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn keep_alive_stores_a_lost_entry_again() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let mut nodes = mesh(&network, &[1, 2, 3, 4, 5, 6], &config);
        settle().await;
        nodes[5]
            .put_with(KEY, EntryType::Single, None, b"kept", true)
            .await
            .unwrap();
        settle().await;

        // the root and its k closest contacts restart empty
        for id in [1, 2, 3, 4] {
            let restarted = TestNode::spawn(&network, id, config.clone());
            let others: Vec<u128> = (1..=6).filter(|other| *other != id).collect();
            restarted.knows(&others);
            nodes[id as usize - 1] = restarted;
        }
        settle().await;
        assert_eq!(nodes[3].values(KEY).await, Err(api::Error::NotFound));

        advance(Duration::from_secs(400)).await;
        assert_eq!(nodes[3].values(KEY).await, Ok(vec![b"kept".to_vec()]));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn keep_alive_stops_when_another_node_owns_the_key() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let mut nodes = mesh(&network, &[1, 2, 3, 4, 5, 6], &config);
        settle().await;
        nodes[5]
            .put_with(KEY, EntryType::Single, None, b"first", true)
            .await
            .unwrap();
        settle().await;

        // the replicas lose the entry and another node claims the key meanwhile
        for id in [1, 2, 3] {
            let restarted = TestNode::spawn(&network, id, config.clone());
            let others: Vec<u128> = (1..=6).filter(|other| *other != id).collect();
            restarted.knows(&others);
            nodes[id as usize - 1] = restarted;
        }
        settle().await;
        nodes[4]
            .put_with(KEY, EntryType::Single, None, b"second", true)
            .await
            .unwrap();

        // the first owner's refresh is rejected, so it gives up and sends nothing anymore
        advance(Duration::from_secs(400)).await;
        assert_eq!(nodes[3].values(KEY).await, Ok(vec![b"second".to_vec()]));
        let sent = network.sent_by(address(6));
        advance(Duration::from_secs(2000)).await;
        assert_eq!(network.sent_by(address(6)), sent);
        assert_eq!(nodes[3].values(KEY).await, Ok(vec![b"second".to_vec()]));
    })
    .await;
}

/// The values of a large Dictionary don't fit into one Pulled response: the receiver of
/// the Restore pulls the remaining pairs again (DHT-15).
#[tokio::test(start_paused = true)]
async fn large_entries_are_pulled_in_rounds() {
    local(async {
        let network = Network::default();
        let config = Config {
            redundancy: 3,
            ..Config::default()
        };
        let nodes = mesh(&network, &[2, 3, 4, 5], &config);
        settle().await;
        // two pairs of the largest value fit into one response
        let value = vec![7; config.max_value_size];
        for id in 0..8 {
            nodes[3]
                .put(
                    KEY,
                    EntryType::Dictionary,
                    identifier(&id.to_string()),
                    &value,
                )
                .await
                .unwrap();
        }

        let sent = network.sent_by(address(1));
        let new = TestNode::spawn(&network, 1, config.clone());
        new.knows(&[2, 3, 4, 5]);
        for node in &nodes {
            node.knows(&[1]);
        }
        settle().await;
        settle().await;
        assert_eq!(new.dump().await[0].elements.len(), 8);
        // the acknowledgement of the proactive restore and one Pull per round
        assert_eq!(network.sent_by(address(1)) - sent, 1 + 4);
    })
    .await;
}

/// The proactive restore (DHT-13) is acknowledged and repeated until the new contact's
/// DHT module answers.
#[tokio::test(start_paused = true)]
async fn restores_reach_a_contact_whose_dht_starts_late() {
    local(async {
        let network = Network::default();
        // no periodic restore within the test
        let config = Config {
            redundancy: 3,
            restore_interval: Duration::from_secs(3600),
            ..Config::default()
        };
        let nodes = mesh(&network, &[2, 3, 4, 5], &config);
        settle().await;
        nodes[3]
            .put(KEY, EntryType::Single, None, b"v")
            .await
            .unwrap();

        // kirad of 1 is up and reported as contact, its DHT module isn't yet
        let new = TestNode::spawn(&network, 1, config.clone());
        new.knows(&[2, 3, 4, 5]);
        network.set_down(address(1), true);
        for node in &nodes {
            node.knows(&[1]);
        }
        settle().await;
        advance(Duration::from_secs(2)).await;
        network.set_down(address(1), false);

        advance(config.rpc_timeout * 3).await;
        assert!(new.holds(KEY).await);
    })
    .await;
}
