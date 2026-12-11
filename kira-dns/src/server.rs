//! The DNS server answering queries for names of the KIRA zone and accepting updates of
//! the names of this node.
//!
//! # Updates
//!
//! Local applications register and remove names of the zone with dynamic updates
//! (RFC 2136), see `docs/dns.md`:
//!
//! - Only AAAA records of the NodeIP of this node; the Update Lease option (RFC 9664) is
//!   the lifetime of the registration, the response carries the lifetime the DHT granted
//!   (ADR-0006).
//! - One name per update (ADR-0007).
//! - Only from the loopback address (ADR-0008).
//! - No prerequisites.
//! - Deleting a record that doesn't exist succeeds.

use std::{
    cell::{
        Cell,
        RefCell,
    },
    collections::HashMap,
    io,
    net::{
        Ipv6Addr,
        SocketAddr,
        SocketAddrV6,
    },
    rc::Rc,
    sync::Arc,
    time::{
        Duration,
        Instant,
    },
};

use kira_northbound::client::Node;
use tokio::{
    net::UdpSocket,
    sync::Semaphore,
    time::timeout,
};

use crate::{
    record::validate_name,
    store::NameStore,
    wire::{
        CLASS_ANY,
        CLASS_IN,
        CLASS_NONE,
        Header,
        Lease,
        OPCODE_QUERY,
        OPCODE_UPDATE,
        Query,
        Rcode,
        Response,
        Soa,
        TYPE_AAAA,
        TYPE_ANY,
        TYPE_SOA,
        Update,
        header_only_response,
        update_response,
    },
};

/// TTL of positive answers (and how long they are cached).
pub const POSITIVE_TTL: Duration = Duration::from_secs(60);
/// TTL of negative answers (and how long they are cached).
pub const NEGATIVE_TTL: Duration = Duration::from_secs(10);
/// Timeout of DHT lookups.
///
/// Below the default timeout of 5 s of the glibc stub resolver.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
/// Timeout of registering or removing a name in the DHT.
pub const STORE_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout of queries relayed to the upstream server.
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(4);
/// Shortest lease requested from the DHT, as recommended by RFC 9664 (section 4.3).
pub const MIN_LEASE: Duration = Duration::from_secs(30);
/// Maximum number of messages handled concurrently, further messages are dropped.
const MAX_CONCURRENT_MESSAGES: usize = 256;
/// Maximum number of cached names.
const MAX_CACHE_ENTRIES: usize = 4096;
/// Maximum backoff between attempts to bind a listen address.
const MAX_BIND_BACKOFF: Duration = Duration::from_secs(30);

/// Configuration of the [DnsServer].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsServerConfig {
    /// The zone names are resolved via the DHT for, e.g. `kira.internal`.
    ///
    /// Lowercase without a trailing dot.
    pub zone: String,
    /// Addresses to listen on.
    pub listen: Vec<SocketAddrV6>,
    /// Server queries for names outside the zone are relayed to.
    ///
    /// Without upstream server, these queries are refused.
    pub upstream: Option<SocketAddrV6>,
    /// The fully qualified name of this node, answered without DHT lookup.
    pub own_name: Option<String>,
    /// The names registered by `kira-dns` itself, which updates can't change.
    pub static_names: Vec<String>,
}

/// This node as reported by kirad, [None] until known.
pub type Identity = Rc<Cell<Option<Node>>>;

/// Result of a name lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Lookup {
    Found(Vec<Ipv6Addr>),
    NotFound,
}

/// How an update changes the registration of this node under a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Register the NodeIP.
    Add,
    /// Remove the registration.
    Delete,
}

/// DNS server resolving names of the KIRA zone with the DHT.
///
/// Only IPv6 is supported: it listens on IPv6 addresses only, ignores messages from
/// IPv4-mapped addresses and only answers AAAA records for names of the zone.
///
/// The server runs on the current thread: [DnsServer::run] must be called within a
/// [LocalSet](tokio::task::LocalSet).
#[derive(Debug)]
pub struct DnsServer<S> {
    config: DnsServerConfig,
    store: S,
    identity: Identity,
    cache: RefCell<HashMap<String, (Instant, Lookup)>>,
}

impl<S: NameStore + 'static> DnsServer<S> {
    /// Creates a new [DnsServer].
    pub fn new(config: DnsServerConfig, store: S, identity: Identity) -> Self {
        Self {
            config,
            store,
            identity,
            cache: RefCell::default(),
        }
    }

    /// Serves on all listen addresses until all sockets fail.
    pub async fn run(self) {
        let server = Rc::new(self);
        let limit = Arc::new(Semaphore::new(MAX_CONCURRENT_MESSAGES));
        let mut tasks = tokio::task::JoinSet::new();
        for addr in server.config.listen.clone() {
            tasks.spawn_local(Rc::clone(&server).serve(addr, Arc::clone(&limit)));
        }
        while tasks.join_next().await.is_some() {}
    }

    async fn serve(self: Rc<Self>, addr: SocketAddrV6, limit: Arc<Semaphore>) {
        let socket = Rc::new(bind(addr).await);
        tracing::info!(%addr, zone = self.config.zone, "DNS server listening");

        let mut buf = vec![0u8; 4096];
        loop {
            let (len, peer) = match socket.recv_from(&mut buf).await {
                Ok(received) => received,
                Err(e) => {
                    tracing::warn!(%addr, error = %e, "Receiving DNS message failed");
                    continue;
                }
            };
            // IPv6 only
            let SocketAddr::V6(peer6) = peer else {
                continue;
            };
            if peer6.ip().to_ipv4_mapped().is_some() {
                continue;
            }
            let Ok(permit) = Arc::clone(&limit).try_acquire_owned() else {
                tracing::warn!(%peer, "Dropping DNS message: too many pending messages");
                continue;
            };
            let msg = buf[..len].to_vec();
            let server = Rc::clone(&self);
            let socket = Rc::clone(&socket);
            tokio::task::spawn_local(async move {
                if let Some(response) = server.handle(&msg, *peer6.ip()).await
                    && let Err(e) = socket.send_to(&response, peer).await
                {
                    tracing::debug!(%peer, error = %e, "Sending DNS response failed");
                }
                drop(permit);
            });
        }
    }
}

impl<S: NameStore> DnsServer<S> {
    /// Returns the response to a message from `from`, or [None] if it is to be dropped.
    pub async fn handle(&self, msg: &[u8], from: Ipv6Addr) -> Option<Vec<u8>> {
        let header = Header::parse(msg)?;
        if header.qr {
            // never answer responses
            return None;
        }
        Some(match header.opcode {
            OPCODE_QUERY => self.query(msg, &header).await,
            OPCODE_UPDATE => self.update(msg, &header, from).await,
            _ => header_only_response(&header, Rcode::NotImp),
        })
    }

    async fn query(&self, msg: &[u8], header: &Header) -> Vec<u8> {
        if header.qdcount != 1 {
            return header_only_response(header, Rcode::FormErr);
        }
        let Ok(query) = Query::parse(msg) else {
            return header_only_response(header, Rcode::FormErr);
        };
        let question = &query.question;
        tracing::debug!(
            name = question.name,
            qtype = question.qtype,
            qclass = question.qclass,
            "Query"
        );

        if !self.in_zone(&question.name) {
            return match self.config.upstream {
                Some(upstream) => relay(msg, upstream)
                    .await
                    .unwrap_or_else(|| Response::new(&query, Rcode::ServFail).build()),
                None => Response::new(&query, Rcode::Refused).build(),
            };
        }
        if question.qclass != CLASS_IN && question.qclass != CLASS_ANY {
            return Response::new(&query, Rcode::Refused).build();
        }

        let soa = Soa {
            zone: self.config.zone.clone(),
            ttl: NEGATIVE_TTL.as_secs() as u32,
        };
        // the zone apex only has a SOA record
        if question.name == self.config.zone {
            let response = Response::new(&query, Rcode::NoError).authoritative();
            let response = match question.qtype {
                TYPE_SOA | TYPE_ANY => response.soa_answer(soa),
                _ => response.soa_authority(soa),
            };
            return response.build();
        }

        match self.lookup(&question.name).await {
            Ok(Lookup::Found(addrs)) if matches!(question.qtype, TYPE_AAAA | TYPE_ANY) => {
                Response::new(&query, Rcode::NoError)
                    .authoritative()
                    .aaaa(addrs, POSITIVE_TTL.as_secs() as u32)
                    .build()
            }
            // NODATA: the name exists but has no records of the queried type (e.g. A)
            Ok(Lookup::Found(_)) => Response::new(&query, Rcode::NoError)
                .authoritative()
                .soa_authority(soa)
                .build(),
            Ok(Lookup::NotFound) => Response::new(&query, Rcode::NxDomain)
                .authoritative()
                .soa_authority(soa)
                .build(),
            Err(e) => {
                tracing::info!(name = question.name, error = %e, "Looking up a name in the DHT failed");
                Response::new(&query, Rcode::ServFail).build()
            }
        }
    }

    /// Applies an update of a name of this node (see the [module](self) documentation).
    async fn update(&self, msg: &[u8], header: &Header, from: Ipv6Addr) -> Vec<u8> {
        // ADR-0008
        if !from.is_loopback() {
            tracing::info!(%from, "Refusing an update from a non-loopback address");
            return header_only_response(header, Rcode::Refused);
        }
        let Ok(update) = Update::parse(msg) else {
            return header_only_response(header, Rcode::FormErr);
        };
        let respond = |rcode| update_response(&update, rcode, None);
        if update.zone.qtype != TYPE_SOA || update.zone.qclass != CLASS_IN {
            return respond(Rcode::FormErr);
        }
        if update.zone.name != self.config.zone {
            return respond(Rcode::NotAuth);
        }
        if update.prerequisites > 0 {
            tracing::info!("Refusing an update with prerequisites");
            return respond(Rcode::NotImp);
        }
        let Some(node) = self.identity.get() else {
            tracing::info!("Refusing an update: NodeIP not known yet");
            return respond(Rcode::ServFail);
        };
        let change = match self.change(&update, node.address) {
            Ok(change) => change,
            Err(rcode) => return respond(rcode),
        };

        // the lease is the requested lifetime of the registration (ADR-0006)
        let requested = update.lease;
        let granted = match change {
            None => Ok(None),
            Some((fqdn, Change::Add)) => {
                let lifetime = requested
                    .map(|lease| Duration::from_secs(u64::from(lease.lease)).max(MIN_LEASE));
                let result = timeout(STORE_TIMEOUT, self.store.register(&fqdn, node, lifetime))
                    .await
                    .unwrap_or_else(|_| Err(timed_out()));
                self.cache.borrow_mut().remove(&fqdn);
                result.map(|granted| {
                    tracing::info!(fqdn, address = %node.address, ?granted, "Registered a name");
                    Some(granted)
                })
            }
            Some((fqdn, Change::Delete)) => {
                let owner = node.id.to_string();
                let result = timeout(STORE_TIMEOUT, self.store.deregister(&fqdn, &owner))
                    .await
                    .unwrap_or_else(|_| Err(timed_out()));
                self.cache.borrow_mut().remove(&fqdn);
                result.map(|()| {
                    tracing::info!(fqdn, "Removed a name");
                    None
                })
            }
        };
        match granted {
            // the granted lease, or the requested one if nothing was registered
            Ok(granted) => {
                let lease = requested.map(|lease| Lease {
                    lease: granted.map_or(lease.lease, |granted| {
                        u32::try_from(granted.as_secs()).unwrap_or(u32::MAX)
                    }),
                    key_lease: lease.key_lease,
                });
                update_response(&update, Rcode::NoError, lease)
            }
            Err(e) => {
                tracing::info!(error = %e, "Applying an update failed");
                respond(Rcode::ServFail)
            }
        }
    }

    /// The name of an update and how it changes the registration of this node, [None]
    /// if it changes nothing.
    ///
    /// The records of the update section are applied in order (RFC 2136, section 3.4.2):
    /// the last change counts.
    fn change(
        &self,
        update: &Update,
        address: Ipv6Addr,
    ) -> Result<Option<(String, Change)>, Rcode> {
        let mut name: Option<&str> = None;
        let mut change = None;
        for record in &update.updates {
            if !self.in_zone(&record.name) {
                return Err(Rcode::NotZone);
            }
            // ADR-0007
            match name {
                Some(name) if name != record.name => {
                    tracing::info!("Refusing an update of several names");
                    return Err(Rcode::Refused);
                }
                _ => name = Some(&record.name),
            }
            let own_record = record.rtype == TYPE_AAAA && record.rdata == address.octets();
            match record.class {
                CLASS_IN if own_record => change = Some(Change::Add),
                CLASS_IN => {
                    tracing::info!(
                        name = record.name,
                        rtype = record.rtype,
                        "Refusing a record other than the AAAA record of the NodeIP"
                    );
                    return Err(Rcode::Refused);
                }
                CLASS_ANY | CLASS_NONE if record.ttl != 0 => return Err(Rcode::FormErr),
                CLASS_ANY if !record.rdata.is_empty() => return Err(Rcode::FormErr),
                // deletes the RRset, or all RRsets of the name
                CLASS_ANY if matches!(record.rtype, TYPE_AAAA | TYPE_ANY) => {
                    change = Some(Change::Delete)
                }
                // deletes the record
                CLASS_NONE if own_record => change = Some(Change::Delete),
                // records that aren't stored can't be deleted
                CLASS_ANY | CLASS_NONE => {}
                _ => return Err(Rcode::FormErr),
            }
        }
        let Some(name) = name else {
            return Ok(None);
        };
        if name == self.config.zone || validate_name(name).is_err() {
            tracing::info!(name, "Refusing an update of an invalid name");
            return Err(Rcode::Refused);
        }
        if self.config.static_names.iter().any(|n| n == name) {
            tracing::info!(
                name,
                "Refusing an update of a name kira-dns registers itself"
            );
            return Err(Rcode::Refused);
        }
        Ok(change.map(|change| (name.to_string(), change)))
    }

    fn in_zone(&self, name: &str) -> bool {
        name == self.config.zone
            || name
                .strip_suffix(self.config.zone.as_str())
                .is_some_and(|prefix| prefix.ends_with('.'))
    }

    async fn lookup(&self, name: &str) -> Result<Lookup, crate::store::StoreError> {
        if self.config.own_name.as_deref() == Some(name)
            && let Some(node) = self.identity.get()
        {
            return Ok(Lookup::Found(vec![node.address]));
        }

        let now = Instant::now();
        if let Some((expires, lookup)) = self.cache.borrow().get(name)
            && *expires > now
        {
            return Ok(lookup.clone());
        }

        let addrs = timeout(LOOKUP_TIMEOUT, self.store.lookup(name))
            .await
            .unwrap_or_else(|_| Err(timed_out()))?;
        let lookup = if addrs.is_empty() {
            Lookup::NotFound
        } else {
            Lookup::Found(addrs)
        };
        tracing::debug!(name, ?lookup, "Looked up a name in the DHT");

        let ttl = match lookup {
            Lookup::Found(_) => POSITIVE_TTL,
            Lookup::NotFound => NEGATIVE_TTL,
        };
        let mut cache = self.cache.borrow_mut();
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.retain(|_, (expires, _)| *expires > now);
            if cache.len() >= MAX_CACHE_ENTRIES {
                cache.clear();
            }
        }
        cache.insert(name.to_string(), (now + ttl, lookup.clone()));
        Ok(lookup)
    }
}

fn timed_out() -> crate::store::StoreError {
    crate::store::StoreError("the DHT module didn't answer in time".to_string())
}

/// Binds the UDP socket, retrying with backoff until it succeeds.
///
/// Binding fails e.g. if the loopback interface is down and `::1` doesn't exist (yet).
async fn bind(addr: SocketAddrV6) -> UdpSocket {
    let mut backoff = Duration::from_secs(1);
    loop {
        match UdpSocket::bind(addr).await {
            Ok(socket) => return socket,
            Err(e) => {
                tracing::error!(
                    %addr,
                    error = %e,
                    retry_in = ?backoff,
                    hint = (e.kind() == io::ErrorKind::AddrNotAvailable)
                        .then_some("is the loopback interface up?"),
                    "Binding the DNS server failed"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BIND_BACKOFF);
            }
        }
    }
}

/// Relays a query to the upstream server and returns its response.
async fn relay(msg: &[u8], upstream: SocketAddrV6) -> Option<Vec<u8>> {
    let result: io::Result<Option<Vec<u8>>> = async {
        let socket = UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).await?;
        socket.connect(upstream).await?;
        socket.send(msg).await?;
        let mut buf = vec![0u8; 4096];
        timeout(UPSTREAM_TIMEOUT, async {
            loop {
                let len = socket.recv(&mut buf).await?;
                // only accept the response with the id of the query
                if len >= 2 && buf[..2] == msg[..2] {
                    return Ok(Some(buf[..len].to_vec()));
                }
            }
        })
        .await
        .unwrap_or(Ok(None))
    }
    .await;
    match result {
        Ok(Some(response)) => Some(response),
        Ok(None) => {
            tracing::info!(%upstream, "Upstream DNS server did not answer in time");
            None
        }
        Err(e) => {
            tracing::info!(%upstream, error = %e, "Relaying a query to the upstream DNS server failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        store::StoreError,
        wire::{
            TYPE_A,
            TYPE_OPT,
            UpdateRecord,
            tests::{
                add,
                delete,
                parse_response,
                query,
                update,
            },
        },
    };

    const ZONE: &str = "kira.internal";

    /// [NameStore] in memory, which records the calls.
    #[derive(Default)]
    struct MockStore {
        /// Registrations by name and owner.
        names: RefCell<BTreeMap<String, BTreeMap<String, Ipv6Addr>>>,
        /// Names whose lookup fails.
        failing: Vec<String>,
        lookups: Cell<usize>,
        /// Requested lifetimes of the registrations.
        registered: RefCell<Vec<(String, Option<Duration>)>>,
        deregistered: RefCell<Vec<(String, String)>>,
    }

    /// The lifetime the mock grants at most.
    const MAX_GRANTED: Duration = Duration::from_secs(3600);
    /// The lifetime the mock grants without request.
    const DEFAULT_GRANTED: Duration = Duration::from_secs(600);

    impl MockStore {
        fn with(self, name: &str, owner: &str, addr: Ipv6Addr) -> Self {
            self.names
                .borrow_mut()
                .entry(name.to_string())
                .or_default()
                .insert(owner.to_string(), addr);
            self
        }
    }

    impl NameStore for MockStore {
        async fn lookup(&self, fqdn: &str) -> Result<Vec<Ipv6Addr>, StoreError> {
            self.lookups.set(self.lookups.get() + 1);
            if self.failing.iter().any(|name| name == fqdn) {
                return Err(StoreError("isolated".to_string()));
            }
            Ok(self
                .names
                .borrow()
                .get(fqdn)
                .map(|owners| owners.values().copied().collect())
                .unwrap_or_default())
        }

        async fn register(
            &self,
            fqdn: &str,
            node: Node,
            lifetime: Option<Duration>,
        ) -> Result<Duration, StoreError> {
            self.registered
                .borrow_mut()
                .push((fqdn.to_string(), lifetime));
            self.names
                .borrow_mut()
                .entry(fqdn.to_string())
                .or_default()
                .insert(node.id.to_string(), node.address);
            Ok(lifetime.map_or(DEFAULT_GRANTED, |lifetime| lifetime.min(MAX_GRANTED)))
        }

        async fn deregister(&self, fqdn: &str, owner: &str) -> Result<(), StoreError> {
            self.deregistered
                .borrow_mut()
                .push((fqdn.to_string(), owner.to_string()));
            if let Some(owners) = self.names.borrow_mut().get_mut(fqdn) {
                owners.remove(owner);
            }
            Ok(())
        }
    }

    fn addr(s: &str) -> Ipv6Addr {
        s.parse().unwrap()
    }

    /// This node: k1 with NodeIP fc00::1.
    fn node() -> Node {
        Node {
            id: "1".parse().unwrap(),
            address: addr("fc00::1"),
        }
    }

    fn server(store: MockStore) -> DnsServer<MockStore> {
        let config = DnsServerConfig {
            zone: ZONE.to_string(),
            listen: vec![],
            upstream: None,
            own_name: Some("k1.kira.internal".to_string()),
            static_names: vec![
                "k1.kira.internal".to_string(),
                "backup.kira.internal".to_string(),
            ],
        };
        DnsServer::new(config, store, Rc::new(Cell::new(Some(node()))))
    }

    fn store() -> MockStore {
        let mut store = MockStore::default()
            .with("k2.kira.internal", "2", addr("fc00::2"))
            .with("k2.kira.internal", "22", addr("fc00::22"));
        store.failing.push("isolated.kira.internal".to_string());
        store
    }

    async fn handle(server: &DnsServer<MockStore>, msg: &[u8]) -> crate::wire::tests::Parsed {
        parse_response(&server.handle(msg, Ipv6Addr::LOCALHOST).await.unwrap())
    }

    fn lease(seconds: u32) -> Option<Lease> {
        Some(Lease {
            lease: seconds,
            key_lease: None,
        })
    }

    #[tokio::test]
    async fn aaaa_found_in_dht() {
        let server = server(store());
        let parsed = handle(&server, &query(9, "k2.kira.internal", TYPE_AAAA, true)).await;
        assert_eq!(parsed.id, 9);
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert!(parsed.aa);
        assert_eq!(parsed.aaaa, vec![addr("fc00::2"), addr("fc00::22")]);
        assert_eq!(parsed.additional_types, vec![TYPE_OPT]);
    }

    #[tokio::test]
    async fn names_are_case_insensitive_and_cached() {
        let server = server(store());
        for name in ["K2.Kira.Internal", "k2.kira.internal"] {
            let parsed = handle(&server, &query(1, name, TYPE_AAAA, false)).await;
            assert_eq!(parsed.aaaa.len(), 2);
        }
        assert_eq!(server.store.lookups.get(), 1);
    }

    #[tokio::test]
    async fn a_query_gives_nodata() {
        let server = server(store());
        let parsed = handle(&server, &query(1, "k2.kira.internal", TYPE_A, false)).await;
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert!(parsed.answer_types.is_empty());
        assert_eq!(parsed.authority_types, vec![TYPE_SOA]);
    }

    #[tokio::test]
    async fn unknown_name_gives_nxdomain() {
        let server = server(store());
        let parsed = handle(
            &server,
            &query(1, "unknown.kira.internal", TYPE_AAAA, false),
        )
        .await;
        assert_eq!(parsed.rcode, Rcode::NxDomain as u8);
        assert_eq!(parsed.authority_types, vec![TYPE_SOA]);
    }

    #[tokio::test]
    async fn dht_failure_gives_servfail() {
        let server = server(store());
        let parsed = handle(
            &server,
            &query(1, "isolated.kira.internal", TYPE_AAAA, false),
        )
        .await;
        assert_eq!(parsed.rcode, Rcode::ServFail as u8);
    }

    #[tokio::test]
    async fn own_name_without_dht_lookup() {
        let server = server(store());
        let parsed = handle(&server, &query(1, "k1.kira.internal", TYPE_AAAA, false)).await;
        assert_eq!(parsed.aaaa, vec![addr("fc00::1")]);
        assert_eq!(server.store.lookups.get(), 0);
    }

    #[tokio::test]
    async fn outside_zone_is_refused_without_upstream() {
        let server = server(store());
        for name in ["example.org", "notkira.internal", "internal"] {
            let parsed = handle(&server, &query(1, name, TYPE_AAAA, false)).await;
            assert_eq!(parsed.rcode, Rcode::Refused as u8);
        }
        assert_eq!(server.store.lookups.get(), 0);
    }

    #[tokio::test]
    async fn zone_apex_has_soa() {
        let server = server(store());
        let parsed = handle(&server, &query(1, ZONE, TYPE_SOA, false)).await;
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert_eq!(parsed.answer_types, vec![TYPE_SOA]);
    }

    #[tokio::test]
    async fn malformed_messages() {
        let server = server(store());
        let local = Ipv6Addr::LOCALHOST;
        // too short: dropped
        assert_eq!(server.handle(&[0; 5], local).await, None);

        // responses are dropped
        let mut msg = query(1, "k2.kira.internal", TYPE_AAAA, false);
        msg[2] |= 0x80;
        assert_eq!(server.handle(&msg, local).await, None);

        // other opcodes are not implemented
        let mut msg = query(1, "k2.kira.internal", TYPE_AAAA, false);
        msg[2] |= 4 << 3; // NOTIFY
        let rsp = server.handle(&msg, local).await.unwrap();
        assert_eq!(rsp[3] & 0xF, Rcode::NotImp as u8);

        // truncated question
        let msg = query(1, "k2.kira.internal", TYPE_AAAA, false);
        let rsp = server.handle(&msg[..msg.len() - 2], local).await.unwrap();
        assert_eq!(rsp[3] & 0xF, Rcode::FormErr as u8);
    }

    #[tokio::test]
    async fn update_registers_with_the_granted_lease() {
        let server = server(store());
        let name = "xyz-service.kira.internal";

        // the lease the DHT granted, shorter than requested
        let parsed = handle(
            &server,
            &update(3, ZONE, &[add(name, addr("fc00::1"))], lease(7200)),
        )
        .await;
        assert_eq!(parsed.id, 3);
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert_eq!(parsed.lease, lease(3600));
        // an 8-byte lease gets an 8-byte response
        let key_lease = Some(Lease {
            lease: 120,
            key_lease: Some(7),
        });
        let parsed = handle(
            &server,
            &update(4, ZONE, &[add(name, addr("fc00::1"))], key_lease),
        )
        .await;
        assert_eq!(parsed.lease, key_lease);
        // without lease: the default lifetime, no option in the response
        let parsed = handle(
            &server,
            &update(5, ZONE, &[add(name, addr("fc00::1"))], None),
        )
        .await;
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert!(parsed.additional_types.is_empty());
        // short leases are raised to the minimum
        let parsed = handle(
            &server,
            &update(6, ZONE, &[add(name, addr("fc00::1"))], lease(1)),
        )
        .await;
        assert_eq!(parsed.lease, lease(30));

        let requested: Vec<Option<Duration>> = server
            .store
            .registered
            .borrow()
            .iter()
            .map(|(fqdn, lifetime)| {
                assert_eq!(fqdn, name);
                *lifetime
            })
            .collect();
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(requested, vec![secs(7200), secs(120), None, secs(30)]);
        // the name resolves to this node
        let parsed = handle(&server, &query(1, name, TYPE_AAAA, false)).await;
        assert_eq!(parsed.aaaa, vec![addr("fc00::1")]);
    }

    #[tokio::test]
    async fn update_deletes_and_invalidates_the_cache() {
        let name = "xyz-service.kira.internal";
        let server = server(store().with(name, &node().id.to_string(), addr("fc00::1")));
        assert_eq!(
            handle(&server, &query(1, name, TYPE_AAAA, false))
                .await
                .aaaa
                .len(),
            1
        );

        let parsed = handle(&server, &update(1, ZONE, &[delete(name)], lease(60))).await;
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        // the lease as requested: nothing was registered
        assert_eq!(parsed.lease, lease(60));
        assert_eq!(
            *server.store.deregistered.borrow(),
            vec![(name.to_string(), node().id.to_string())]
        );
        assert_eq!(
            handle(&server, &query(1, name, TYPE_AAAA, false))
                .await
                .rcode,
            Rcode::NxDomain as u8
        );

        // deleting again succeeds
        let parsed = handle(&server, &update(2, ZONE, &[delete(name)], None)).await;
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        // deleting a single record, of this node
        let mut record = add(name, addr("fc00::1"));
        record.class = CLASS_NONE;
        record.ttl = 0;
        let parsed = handle(&server, &update(3, ZONE, &[record], None)).await;
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert_eq!(server.store.deregistered.borrow().len(), 3);
    }

    #[tokio::test]
    async fn update_applies_the_last_change() {
        let server = server(store());
        let name = "xyz-service.kira.internal";
        let records = [delete(name), add(name, addr("fc00::1"))];
        assert_eq!(
            handle(&server, &update(1, ZONE, &records, None))
                .await
                .rcode,
            0
        );
        assert_eq!(server.store.registered.borrow().len(), 1);
        assert!(server.store.deregistered.borrow().is_empty());

        // records that aren't stored can't be deleted: no change
        let mut other = delete(name);
        other.rtype = TYPE_A;
        assert_eq!(
            handle(&server, &update(2, ZONE, &[other], None))
                .await
                .rcode,
            0
        );
        assert!(server.store.deregistered.borrow().is_empty());
    }

    #[tokio::test]
    async fn update_restrictions() {
        let server = server(store());
        let own = addr("fc00::1");
        let rcode = |rsp: Option<Vec<u8>>| parse_response(&rsp.unwrap()).rcode;
        let cases: Vec<(&str, Vec<u8>, Rcode)> = vec![
            (
                "several names (ADR-0007)",
                update(
                    1,
                    ZONE,
                    &[add("a.kira.internal", own), add("b.kira.internal", own)],
                    None,
                ),
                Rcode::Refused,
            ),
            (
                "another address",
                update(1, ZONE, &[add("a.kira.internal", addr("fc00::2"))], None),
                Rcode::Refused,
            ),
            (
                "another type",
                update(
                    1,
                    ZONE,
                    &[UpdateRecord {
                        rtype: TYPE_A,
                        rdata: vec![10, 0, 0, 1],
                        ..add("a.kira.internal", own)
                    }],
                    None,
                ),
                Rcode::Refused,
            ),
            (
                "a name kira-dns registers",
                update(1, ZONE, &[add("backup.kira.internal", own)], None),
                Rcode::Refused,
            ),
            (
                "the zone apex",
                update(1, ZONE, &[add(ZONE, own)], None),
                Rcode::Refused,
            ),
            (
                "an invalid name",
                update(1, ZONE, &[add("a_b.kira.internal", own)], None),
                Rcode::Refused,
            ),
            (
                "outside the zone",
                update(1, ZONE, &[add("a.example.org", own)], None),
                Rcode::NotZone,
            ),
            (
                "another zone",
                update(1, "example.org", &[add("a.example.org", own)], None),
                Rcode::NotAuth,
            ),
        ];
        for (case, msg, expected) in cases {
            assert_eq!(
                rcode(server.handle(&msg, Ipv6Addr::LOCALHOST).await),
                expected as u8,
                "{case}"
            );
        }

        // prerequisites aren't supported: the record becomes a prerequisite
        let mut msg = update(1, ZONE, &[delete("a.kira.internal")], None);
        msg[7] = 1;
        msg[9] = 0;
        assert_eq!(
            rcode(server.handle(&msg, Ipv6Addr::LOCALHOST).await),
            Rcode::NotImp as u8
        );

        // only from the loopback address (ADR-0008)
        let msg = update(1, ZONE, &[add("a.kira.internal", own)], None);
        assert_eq!(rcode(server.handle(&msg, own).await), Rcode::Refused as u8);

        assert!(server.store.registered.borrow().is_empty());
        assert!(server.store.deregistered.borrow().is_empty());
    }

    #[tokio::test]
    async fn update_without_identity_fails() {
        let server = server(store());
        server.identity.set(None);
        let msg = update(1, ZONE, &[add("a.kira.internal", addr("fc00::1"))], None);
        assert_eq!(handle(&server, &msg).await.rcode, Rcode::ServFail as u8);
    }

    #[tokio::test]
    async fn served_over_udp() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let server = Rc::new(server(store()));
                let addr = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0);
                let socket = UdpSocket::bind(addr).await.unwrap();
                let SocketAddr::V6(addr) = socket.local_addr().unwrap() else {
                    unreachable!()
                };
                drop(socket);
                tokio::task::spawn_local(server.serve(addr, Arc::new(Semaphore::new(1))));

                let client = UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0))
                    .await
                    .unwrap();
                client.connect(addr).await.unwrap();
                let mut buf = [0u8; 512];
                let len = timeout(Duration::from_secs(5), async {
                    loop {
                        client
                            .send(&query(3, "k2.kira.internal", TYPE_AAAA, false))
                            .await
                            .unwrap();
                        if let Ok(Ok(len)) =
                            timeout(Duration::from_millis(100), client.recv(&mut buf)).await
                        {
                            return len;
                        }
                    }
                })
                .await
                .unwrap();
                assert_eq!(parse_response(&buf[..len]).aaaa.len(), 2);
            })
            .await;
    }
}
