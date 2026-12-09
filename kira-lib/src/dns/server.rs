//! The DNS server answering queries for names of the KIRA zone.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{
        Ipv6Addr,
        SocketAddr,
        SocketAddrV6,
    },
    sync::{
        Arc,
        Mutex,
    },
    time::{
        Duration,
        Instant,
    },
};

use kira_r2kad::domain::{
    NodeId,
    protocol_message::dht::LHTOutput,
};
use tokio::{
    net::UdpSocket,
    sync::Semaphore,
    time::timeout,
};

use super::{
    record::{
        decode_aaaa,
        dht_key,
    },
    wire::{
        CLASS_ANY,
        CLASS_IN,
        Header,
        OPCODE_QUERY,
        Query,
        Rcode,
        Response,
        Soa,
        TYPE_AAAA,
        TYPE_ANY,
        TYPE_SOA,
        header_only_response,
    },
};
use crate::dht::{
    DhtClient,
    DhtError,
};

/// TTL of positive answers (and how long they are cached).
pub const POSITIVE_TTL: Duration = Duration::from_secs(60);
/// TTL of negative answers (and how long they are cached).
pub const NEGATIVE_TTL: Duration = Duration::from_secs(10);
/// Timeout of DHT lookups.
///
/// Below the default timeout of 5 s of the glibc stub resolver.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(4);
/// Timeout of queries relayed to the upstream server.
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum number of queries handled concurrently, further queries are dropped.
const MAX_CONCURRENT_QUERIES: usize = 256;
/// Maximum number of cached names.
const MAX_CACHE_ENTRIES: usize = 4096;
/// Maximum backoff between attempts to bind a listen address.
const MAX_BIND_BACKOFF: Duration = Duration::from_secs(30);

/// Storage the names are looked up in, usually the DHT ([DhtClient]).
pub trait NameStore: Send + Sync + 'static {
    /// Fetches all values stored under the key.
    fn fetch(&self, key: NodeId) -> impl Future<Output = Result<LHTOutput, DhtError>> + Send;
}

impl NameStore for DhtClient {
    fn fetch(&self, key: NodeId) -> impl Future<Output = Result<LHTOutput, DhtError>> + Send {
        DhtClient::fetch(self, key, LOOKUP_TIMEOUT)
    }
}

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
    /// The fully qualified name and address of this node, answered without DHT lookup.
    pub local: Option<(String, Ipv6Addr)>,
}

/// Result of a name lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Lookup {
    Found(Vec<Ipv6Addr>),
    NotFound,
}

/// DNS server resolving names of the KIRA zone with the DHT.
///
/// Only IPv6 is supported: it listens on IPv6 addresses only, ignores queries from
/// IPv4-mapped addresses and only answers AAAA records for names of the zone.
#[derive(Debug)]
pub struct DnsServer<S> {
    config: DnsServerConfig,
    store: S,
    cache: Mutex<HashMap<String, (Instant, Lookup)>>,
}

impl<S: NameStore> DnsServer<S> {
    /// Creates a new [DnsServer].
    pub fn new(config: DnsServerConfig, store: S) -> Self {
        Self {
            config,
            store,
            cache: Mutex::default(),
        }
    }

    /// Serves queries on all listen addresses until all sockets fail.
    pub async fn run(self) {
        let server = Arc::new(self);
        let limit = Arc::new(Semaphore::new(MAX_CONCURRENT_QUERIES));
        let mut tasks = tokio::task::JoinSet::new();
        for addr in server.config.listen.clone() {
            tasks.spawn(Arc::clone(&server).serve(addr, Arc::clone(&limit)));
        }
        while tasks.join_next().await.is_some() {}
    }

    async fn serve(self: Arc<Self>, addr: SocketAddrV6, limit: Arc<Semaphore>) {
        let socket = Arc::new(bind(addr).await);
        log::info!(target: "dns", "DNS server listening on {addr} for zone {}", self.config.zone);

        let mut buf = vec![0u8; 4096];
        loop {
            let (len, peer) = match socket.recv_from(&mut buf).await {
                Ok(received) => received,
                Err(e) => {
                    log::warn!(target: "dns", "Receiving DNS query on {addr} failed: {e}");
                    continue;
                }
            };
            // IPv6 only
            if let SocketAddr::V6(peer6) = peer
                && peer6.ip().to_ipv4_mapped().is_some()
            {
                continue;
            }
            let Ok(permit) = Arc::clone(&limit).try_acquire_owned() else {
                log::warn!(target: "dns", "Dropping DNS query from {peer}: too many pending queries");
                continue;
            };
            let query = buf[..len].to_vec();
            let server = Arc::clone(&self);
            let socket = Arc::clone(&socket);
            tokio::spawn(async move {
                if let Some(response) = server.handle(&query).await
                    && let Err(e) = socket.send_to(&response, peer).await
                {
                    log::debug!(target: "dns", "Sending DNS response to {peer} failed: {e}");
                }
                drop(permit);
            });
        }
    }

    /// Returns the response to a query, or [None] if the message is to be dropped.
    pub async fn handle(&self, msg: &[u8]) -> Option<Vec<u8>> {
        let header = Header::parse(msg)?;
        if header.qr {
            // never answer responses
            return None;
        }
        if header.opcode != OPCODE_QUERY {
            return Some(header_only_response(&header, Rcode::NotImp));
        }
        if header.qdcount != 1 {
            return Some(header_only_response(&header, Rcode::FormErr));
        }
        let Ok(query) = Query::parse(msg) else {
            return Some(header_only_response(&header, Rcode::FormErr));
        };
        let question = &query.question;
        log::debug!(
            target: "dns",
            "Query for {} (type {}, class {})",
            question.name, question.qtype, question.qclass
        );

        if !self.in_zone(&question.name) {
            return match self.config.upstream {
                Some(upstream) => Some(
                    relay(msg, upstream)
                        .await
                        .unwrap_or_else(|| Response::new(&query, Rcode::ServFail).build()),
                ),
                None => Some(Response::new(&query, Rcode::Refused).build()),
            };
        }
        if question.qclass != CLASS_IN && question.qclass != CLASS_ANY {
            return Some(Response::new(&query, Rcode::Refused).build());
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
            return Some(response.build());
        }

        Some(match self.lookup(&question.name).await {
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
                log::info!(target: "dns", "Looking up {} in the DHT failed: {e}", question.name);
                Response::new(&query, Rcode::ServFail).build()
            }
        })
    }

    fn in_zone(&self, name: &str) -> bool {
        name == self.config.zone
            || name
                .strip_suffix(self.config.zone.as_str())
                .is_some_and(|prefix| prefix.ends_with('.'))
    }

    async fn lookup(&self, name: &str) -> Result<Lookup, DhtError> {
        if let Some((local_name, addr)) = &self.config.local
            && local_name == name
        {
            return Ok(Lookup::Found(vec![*addr]));
        }

        let now = Instant::now();
        if let Some((expires, lookup)) = self.cache.lock().unwrap().get(name)
            && *expires > now
        {
            return Ok(lookup.clone());
        }

        let lookup = match self.store.fetch(dht_key(name)).await {
            Ok(values) => {
                let addrs = decode_aaaa(values.iter().map(|v| &**v));
                if addrs.is_empty() {
                    Lookup::NotFound
                } else {
                    Lookup::Found(addrs)
                }
            }
            Err(DhtError::NotFound) => Lookup::NotFound,
            Err(e) => return Err(e),
        };
        log::debug!(target: "dns", "Looked up {name} in the DHT: {lookup:?}");

        let ttl = match lookup {
            Lookup::Found(_) => POSITIVE_TTL,
            Lookup::NotFound => NEGATIVE_TTL,
        };
        let mut cache = self.cache.lock().unwrap();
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

/// Binds the UDP socket, retrying with backoff until it succeeds.
///
/// Binding fails e.g. if the loopback interface is down and `::1` doesn't exist (yet).
async fn bind(addr: SocketAddrV6) -> UdpSocket {
    let mut backoff = Duration::from_secs(1);
    loop {
        match UdpSocket::bind(addr).await {
            Ok(socket) => return socket,
            Err(e) => {
                log::error!(
                    target: "dns",
                    "Binding the DNS server to {addr} failed, retrying in {}s: {e}{}",
                    backoff.as_secs(),
                    if e.kind() == io::ErrorKind::AddrNotAvailable {
                        " (is the loopback interface up?)"
                    } else {
                        ""
                    }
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
            log::info!(target: "dns", "Upstream DNS server {upstream} did not answer in time");
            None
        }
        Err(e) => {
            log::info!(target: "dns", "Relaying query to upstream DNS server {upstream} failed: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{
        AtomicUsize,
        Ordering,
    };

    use super::*;
    use crate::dns::{
        record::encode_aaaa,
        wire::{
            TYPE_A,
            TYPE_OPT,
            tests::{
                parse_response,
                query,
            },
        },
    };

    /// [NameStore] with fixed content which counts the fetches.
    #[derive(Default)]
    struct MockStore {
        names: HashMap<NodeId, Result<LHTOutput, DhtError>>,
        fetches: AtomicUsize,
    }

    impl MockStore {
        fn with(mut self, name: &str, result: Result<LHTOutput, DhtError>) -> Self {
            self.names.insert(dht_key(name), result);
            self
        }
    }

    impl NameStore for MockStore {
        async fn fetch(&self, key: NodeId) -> Result<LHTOutput, DhtError> {
            self.fetches.fetch_add(1, Ordering::Relaxed);
            self.names
                .get(&key)
                .cloned()
                .unwrap_or(Err(DhtError::NotFound))
        }
    }

    fn addr(s: &str) -> Ipv6Addr {
        s.parse().unwrap()
    }

    fn server(store: MockStore) -> DnsServer<MockStore> {
        let config = DnsServerConfig {
            zone: "kira.internal".to_string(),
            listen: vec![],
            upstream: None,
            local: Some(("k1.kira.internal".to_string(), addr("fc00::1"))),
        };
        DnsServer::new(config, store)
    }

    fn store() -> MockStore {
        MockStore::default()
            .with(
                "k2.kira.internal",
                Ok(vec![
                    encode_aaaa(addr("fc00::2")),
                    encode_aaaa(addr("fc00::22")),
                ]),
            )
            .with("broken.kira.internal", Ok(vec![Arc::from(&b"junk"[..])]))
            .with("isolated.kira.internal", Err(DhtError::Isolated))
    }

    #[tokio::test]
    async fn aaaa_found_in_dht() {
        let server = server(store());
        let rsp = server
            .handle(&query(9, "k2.kira.internal", TYPE_AAAA, true))
            .await
            .unwrap();
        let parsed = parse_response(&rsp);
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
            let rsp = server.handle(&query(1, name, TYPE_AAAA, false)).await;
            assert_eq!(parse_response(&rsp.unwrap()).aaaa.len(), 2);
        }
        assert_eq!(server.store.fetches.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_query_gives_nodata() {
        let server = server(store());
        let rsp = server
            .handle(&query(1, "k2.kira.internal", TYPE_A, false))
            .await
            .unwrap();
        let parsed = parse_response(&rsp);
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert!(parsed.answer_types.is_empty());
        assert_eq!(parsed.authority_types, vec![TYPE_SOA]);
    }

    #[tokio::test]
    async fn unknown_name_gives_nxdomain() {
        let server = server(store());
        for name in ["unknown.kira.internal", "broken.kira.internal"] {
            let rsp = server.handle(&query(1, name, TYPE_AAAA, false)).await;
            let parsed = parse_response(&rsp.unwrap());
            assert_eq!(parsed.rcode, Rcode::NxDomain as u8, "{name}");
            assert_eq!(parsed.authority_types, vec![TYPE_SOA]);
        }
    }

    #[tokio::test]
    async fn dht_failure_gives_servfail() {
        let server = server(store());
        let rsp = server
            .handle(&query(1, "isolated.kira.internal", TYPE_AAAA, false))
            .await;
        assert_eq!(parse_response(&rsp.unwrap()).rcode, Rcode::ServFail as u8);
    }

    #[tokio::test]
    async fn own_name_without_dht_lookup() {
        let server = server(store());
        let rsp = server
            .handle(&query(1, "k1.kira.internal", TYPE_AAAA, false))
            .await;
        assert_eq!(parse_response(&rsp.unwrap()).aaaa, vec![addr("fc00::1")]);
        assert_eq!(server.store.fetches.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn outside_zone_is_refused_without_upstream() {
        let server = server(store());
        for name in ["example.org", "notkira.internal", "internal"] {
            let rsp = server.handle(&query(1, name, TYPE_AAAA, false)).await;
            assert_eq!(parse_response(&rsp.unwrap()).rcode, Rcode::Refused as u8);
        }
        assert_eq!(server.store.fetches.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn zone_apex_has_soa() {
        let server = server(store());
        let rsp = server
            .handle(&query(1, "kira.internal", TYPE_SOA, false))
            .await;
        let parsed = parse_response(&rsp.unwrap());
        assert_eq!(parsed.rcode, Rcode::NoError as u8);
        assert_eq!(parsed.answer_types, vec![TYPE_SOA]);
    }

    #[tokio::test]
    async fn malformed_queries() {
        let server = server(store());
        // too short: dropped
        assert_eq!(server.handle(&[0; 5]).await, None);

        // responses are dropped
        let mut msg = query(1, "k2.kira.internal", TYPE_AAAA, false);
        msg[2] |= 0x80;
        assert_eq!(server.handle(&msg).await, None);

        // other opcodes are not implemented
        let mut msg = query(1, "k2.kira.internal", TYPE_AAAA, false);
        msg[2] |= 5 << 3; // UPDATE
        let rsp = server.handle(&msg).await.unwrap();
        assert_eq!(rsp[3] & 0xF, Rcode::NotImp as u8);

        // truncated question
        let msg = query(1, "k2.kira.internal", TYPE_AAAA, false);
        let rsp = server.handle(&msg[..msg.len() - 2]).await.unwrap();
        assert_eq!(rsp[3] & 0xF, Rcode::FormErr as u8);
    }

    #[tokio::test]
    async fn served_over_udp() {
        let config = DnsServerConfig {
            zone: "kira.internal".to_string(),
            listen: vec![],
            upstream: None,
            local: None,
        };
        let server = Arc::new(DnsServer::new(config, store()));
        let addr = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0);
        let socket = UdpSocket::bind(addr).await.unwrap();
        let SocketAddr::V6(addr) = socket.local_addr().unwrap() else {
            unreachable!()
        };
        drop(socket);
        tokio::spawn(server.serve(addr, Arc::new(Semaphore::new(1))));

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
    }
}
