//! `kellyd`: KeLLy topology discovery daemon running next to `kirad`.
//!
//! - Reads the routing state of the local `kirad` through its northbound varlink interface.
//! - Exchanges KeLLy messages with the `kellyd`s of other nodes over UDP, sending queries to
//!   KeyIPs (key-based routing) and all other messages to NodeIPs.
//! - Offers a REST API to start a discovery and to read the discovered topology.

use std::{
    net::{
        Ipv6Addr,
        SocketAddr,
        SocketAddrV6,
    },
    sync::Arc,
    time::{
        Duration,
        Instant,
    },
};

use axum::{
    Json,
    Router,
    extract::{
        Query,
        State,
    },
    http::{
        StatusCode,
        header,
    },
    response::{
        Html,
        IntoResponse,
        Response,
    },
    routing::{
        get,
        post,
    },
};
use clap::Parser;
use futures::StreamExt;
use kira_kelly::{
    Config,
    Destination,
    DiscoveryOptions,
    Kelly,
    UNTIL_COMPLETE,
    graph::LinkOrigin,
    kelly::{
        DiscoveryResult,
        DiscoveryStats,
        MonitorStats,
    },
    link_completion::Stage,
    messages::{
        Envelope,
        Message,
    },
    table::TableInfo,
};
use kira_northbound::{
    UnderlayNeighborStateView,
    UnderlayNeighborTableView,
    client::{
        ClientError,
        KiraClient,
        MonitorSelection,
        RoutingTableEvent,
        UnderlayNeighborFilter,
    },
};
use kira_r2kad::domain::{
    Ipv6Prefix16,
    NodeId,
    northbound::SubnetView,
};
use serde::{
    Deserialize,
    Serialize,
};
use tokio::{
    net::UdpSocket,
    sync::{
        mpsc,
        oneshot,
    },
    time::sleep_until,
};

/// KeLLy topology discovery daemon.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Varlink address of the northbound interface of kirad (`unix:PATH` or `unix:@NAME`).
    #[clap(long, env = "KIRAD_VARLINK", default_value = kira_northbound::DEFAULT_ADDRESS)]
    kirad: String,
    /// UDP port of the KeLLy messages, the same on all nodes.
    #[clap(long, env = "KELLY_PORT", default_value_t = 19220)]
    port: u16,
    /// Address of the REST API.
    #[clap(long, env = "KELLY_API", default_value = "[::]:8081")]
    api: SocketAddr,
    /// Maximum number of ID space walks in parallel.
    #[clap(long, default_value_t = 64)]
    max_parallel_walks: usize,
    /// Maximum number of queries waiting for their answer at a time.
    #[clap(long, default_value_t = 16)]
    max_outstanding_queries: usize,
    /// Time to wait for the answer to a query in milliseconds.
    #[clap(long, default_value_t = 1500)]
    query_timeout_ms: u64,
    /// Interval of rediscovering the topology while monitoring, in seconds (0: never).
    #[clap(long, default_value_t = 0)]
    rediscovery_secs: u64,
}

/// Maximum size of a received datagram.
const MAX_DATAGRAM: usize = 65536;
/// Receive buffer of the socket.
///
/// The answers to queries are routing tables of several datagrams each, which arrive in
/// bursts while a discovery runs. The default buffer of the kernel (208 KiB) dropped
/// most of them at 3000 nodes. With at most [Config::max_outstanding_queries] answers of
/// about 25 KiB on the way, 1 MiB takes them up.
const RECEIVE_BUFFER: usize = 1 << 20;

/// Enlarges the receive buffer of the socket to [RECEIVE_BUFFER]: beyond
/// `net.core.rmem_max` with `CAP_NET_ADMIN`, otherwise up to it.
fn enlarge_receive_buffer(socket: &UdpSocket) {
    use nix::sys::socket::{
        getsockopt,
        setsockopt,
        sockopt,
    };
    if setsockopt(socket, sockopt::RcvBufForce, &RECEIVE_BUFFER).is_err() {
        let _ = setsockopt(socket, sockopt::RcvBuf, &RECEIVE_BUFFER);
    }
    // Linux reports twice the size set, the rest is for its bookkeeping
    match getsockopt(socket, sockopt::RcvBuf) {
        Ok(size) if size / 2 >= RECEIVE_BUFFER => {
            tracing::debug!(bytes = size / 2, "receive buffer enlarged");
        }
        Ok(size) => tracing::warn!(
            bytes = size / 2,
            wanted = RECEIVE_BUFFER,
            "receive buffer smaller than wanted: answers may be lost (raise net.core.rmem_max)"
        ),
        Err(e) => tracing::warn!(error = %e, "reading the size of the receive buffer failed"),
    }
}
/// Delay to collect changes of the routing state before reading it again.
const REFRESH_DELAY: Duration = Duration::from_secs(1);
/// Maximum time between two reads of the routing table while it changes.
///
/// kirad answers requests in the same event loop as protocol messages, and its routing
/// table changes all the time while the network converges: reading the whole table
/// after each change slowed the convergence of 5000 kirads on six hosts down a lot.
const MAX_TABLE_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// The time between two reads of the routing table is at least this multiple of the time
/// kirad took to answer the last one, up to [MAX_TABLE_REFRESH_INTERVAL].
///
/// A kirad that answers at once isn't busy, and changes are read after [REFRESH_DELAY], so
/// that the link parameters reach new nodes in the discovery range soon. A kirad that lags
/// behind answers late, and the table is read less often.
const TABLE_REFRESH_BACKOFF: u32 = 20;

/// When to read the routing table again after a change, given when it was read last and
/// how long kirad took to answer.
fn table_refresh_deadline(
    now: tokio::time::Instant,
    last_read: Option<(tokio::time::Instant, Duration)>,
) -> tokio::time::Instant {
    let at = now + REFRESH_DELAY;
    last_read.map_or(at, |(read, took)| {
        at.max(read + (took * TABLE_REFRESH_BACKOFF).min(MAX_TABLE_REFRESH_INTERVAL))
    })
}

/// Reads the routing state of kirad into [Kelly] when it changed.
struct StateReader {
    /// Client of kirad's northbound interface.
    kirad: KiraClient,
    kirad_address: String,
    /// When to read the routing table, if it changed.
    table_at: Option<tokio::time::Instant>,
    /// When the routing table was read last, and how long kirad took to answer.
    table_read: Option<(tokio::time::Instant, Duration)>,
    /// The underlay neighbors and the state sequence number Kelly knows.
    neighbors: (Vec<NodeId>, u32),
}

impl StateReader {
    /// Applies a notification of kirad.
    fn changed(&mut self, event: RoutingTableEvent, kelly: &mut Kelly) {
        match event {
            // the initial state after (re)subscribing: everything may have changed
            RoutingTableEvent::RoutingTable(view) => {
                self.table_at = None;
                kelly.update_table(TableInfo::new(&view), Instant::now());
            }
            RoutingTableEvent::UnderlayNeighborTable(view) => {
                // also changes of tentative neighbors, which Kelly doesn't know
                let neighbors = bidirectional(&view);
                if neighbors != self.neighbors {
                    self.neighbors = neighbors.clone();
                    kelly.update_neighbors(neighbors.0, neighbors.1, Instant::now());
                }
            }
            // collect changes before reading the routing table again
            RoutingTableEvent::Contact(_) | RoutingTableEvent::Bucket(_) => {
                let (now, read) = (tokio::time::Instant::now(), self.table_read);
                self.table_at
                    .get_or_insert_with(|| table_refresh_deadline(now, read));
            }
        }
    }

    async fn read_table(&mut self, kelly: &mut Kelly) {
        self.table_at = None;
        let started = tokio::time::Instant::now();
        match ask(self.kirad.routing_table()).await {
            Ok(view) => {
                self.table_read = Some((started, started.elapsed()));
                kelly.update_table(TableInfo::new(&view), Instant::now());
            }
            Err(e) => {
                tracing::warn!(error = %e, "reading the routing table failed, reconnecting");
                // e.g. timed out while kirad is busy: try again, but not soon
                self.table_read = Some((started, MAX_TABLE_REFRESH_INTERVAL));
                self.kirad = connect_kirad(&self.kirad_address).await;
                let now = tokio::time::Instant::now();
                self.table_at = Some(table_refresh_deadline(now, self.table_read));
            }
        }
    }

    /// Reads the changes not read yet right away: before answering a query or starting a
    /// discovery, which mustn't rely on a routing table that is up to
    /// [MAX_TABLE_REFRESH_INTERVAL] old, as nodes missing from it would be missed.
    async fn read_changes(&mut self, kelly: &mut Kelly) {
        if self.table_at.is_some() {
            self.read_table(kelly).await;
        }
    }
}

/// How long a request waits for kirad's answer.
///
/// kirad answers requests in the same event loop as protocol messages,
/// so they may take long while the network converges.
const KIRAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits at most [KIRAD_TIMEOUT] for the answer of kirad to `request`.
///
/// After a timeout, the answer may still arrive: the connection has to be replaced.
async fn ask<T>(
    request: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, Box<dyn std::error::Error>> {
    Ok(tokio::time::timeout(KIRAD_TIMEOUT, request).await??)
}

/// The underlay neighbors with a link working in both directions, and the state sequence
/// number of the node.
async fn neighbors(
    kirad: &mut KiraClient,
) -> Result<(Vec<NodeId>, u32), Box<dyn std::error::Error>> {
    let table = ask(kirad.underlay_neighbor_table(UnderlayNeighborFilter::bidirectional())).await?;

    Ok(bidirectional(&table))
}

/// The underlay neighbors of `table` with a link working in both directions, and the state
/// sequence number of the node.
fn bidirectional(table: &UnderlayNeighborTableView) -> (Vec<NodeId>, u32) {
    // sorted by NodeId
    let neighbors = table
        .neighbors
        .iter()
        .filter(|neighbor| neighbor.state == UnderlayNeighborStateView::Bidirectional)
        .map(|neighbor| neighbor.id)
        .collect();
    (neighbors, table.state_seq_nr)
}

/// Connects to the northbound interface of kirad, retrying until kirad serves it.
async fn connect_kirad(address: &str) -> KiraClient {
    loop {
        match KiraClient::connect(address) {
            Ok(client) => return client,
            Err(e) => {
                tracing::info!(address, error = %e, "waiting for kirad's varlink interface");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Addresses of the nodes and keys.
#[derive(Debug, Clone, Copy)]
struct Addressing {
    node_ip_prefix: Ipv6Prefix16,
    key_ip_prefix: Ipv6Prefix16,
    port: u16,
}

impl Addressing {
    fn address(prefix: Ipv6Prefix16, id: &NodeId) -> Ipv6Addr {
        Ipv6Addr::from_bits((u128::from(prefix.bits()) << NodeId::BITS) | u128::from(*id))
    }

    fn socket_address(&self, destination: Destination) -> SocketAddr {
        let ip = match destination {
            Destination::Key(key) => Self::address(self.key_ip_prefix, &key),
            Destination::Node(node) => Self::address(self.node_ip_prefix, &node),
        };
        SocketAddr::V6(SocketAddrV6::new(ip, self.port, 0, 0))
    }
}

// ========== REST API ==========

/// The GUI showing the discovered topology, served at `/`.
///
/// A single self-contained page (no external resources) using the endpoints below.
const GUI: &str = include_str!("../../gui/index.html");

async fn gui() -> Html<&'static str> {
    Html(GUI)
}

#[derive(Debug, Deserialize)]
struct DiscoverParams {
    /// Stage of the link calculation: 0 (none) to 3 (brute force).
    #[serde(default = "default_completion")]
    completion: u8,
    /// Maximum number of rounds of queries to nodes with missing links: until no node is
    /// left to query if absent, none with 0.
    #[serde(default)]
    requery: Option<u32>,
    /// Keep the topology up to date afterwards.
    #[serde(default)]
    monitor: bool,
}

fn default_completion() -> u8 {
    2
}

#[derive(Debug, Deserialize)]
struct TopologyParams {
    #[serde(default)]
    format: Option<String>,
}

#[derive(Debug, Serialize)]
struct LinkView {
    a: String,
    b: String,
    origin: LinkOrigin,
}

#[derive(Debug, Serialize)]
struct TopologyView {
    root: String,
    /// Whether all nodes are guaranteed to be discovered.
    all_nodes: bool,
    uncovered: Vec<SubnetView>,
    incomplete_nodes: usize,
    /// Nodes of unknown link parameters that weren't queried: their links can't be checked.
    unverified_nodes: usize,
    /// Prefix of the NodeIPs, e.g. `fc00::/16`: a node's NodeIP is the prefix followed by its
    /// NodeId.
    node_ip_prefix: String,
    /// Nodes whose routing tables were received, in the ID space walk or re-queried.
    queried: Vec<String>,
    /// Nodes queried for their missing links, whether they answered or not.
    requeried: Vec<String>,
    nodes: Vec<String>,
    links: Vec<LinkView>,
    stats: DiscoveryStats,
    monitoring: MonitorStats,
}

impl TopologyView {
    fn new(
        root: NodeId,
        node_ip_prefix: Ipv6Prefix16,
        result: &DiscoveryResult,
        monitoring: MonitorStats,
    ) -> Self {
        Self {
            root: root.to_string(),
            all_nodes: result.all_nodes(),
            uncovered: result
                .uncovered
                .iter()
                .map(|s| SubnetView::from(*s))
                .collect(),
            incomplete_nodes: result.incomplete_nodes,
            unverified_nodes: result.unverified_nodes,
            node_ip_prefix: node_ip_prefix.to_string(),
            queried: result.queried.iter().map(NodeId::to_string).collect(),
            requeried: result.requeried.iter().map(NodeId::to_string).collect(),
            nodes: result.topology.nodes().map(NodeId::to_string).collect(),
            links: result
                .topology
                .links()
                .map(|(a, b, origin)| LinkView {
                    a: a.to_string(),
                    b: b.to_string(),
                    origin,
                })
                .collect(),
            stats: result.stats.clone(),
            monitoring,
        }
    }
}

#[derive(Debug, Serialize)]
struct StatsView {
    root: String,
    /// Prefix of the NodeIPs, e.g. `fc00::/16`.
    node_ip_prefix: String,
    discovering: bool,
    discovery: Option<DiscoveryStats>,
    monitoring: MonitorStats,
    /// Monitors registered at this node as relay.
    monitors: usize,
    /// Link parameters received from nodes in the discovery range.
    known_params: usize,
    /// Size of the discovery range of the node in contacts.
    range_contacts: usize,
}

enum Command {
    Discover(
        DiscoveryOptions,
        oneshot::Sender<Result<TopologyView, String>>,
    ),
    Topology(oneshot::Sender<Option<(TopologyView, String)>>),
    Stats(oneshot::Sender<StatsView>),
}

type ApiState = Arc<mpsc::Sender<Command>>;

async fn discover(State(state): State<ApiState>, Query(params): Query<DiscoverParams>) -> Response {
    let options = DiscoveryOptions {
        stage: Stage::from_number(params.completion),
        requery_rounds: params.requery.unwrap_or(UNTIL_COMPLETE),
        monitor: params.monitor,
    };
    let (tx, rx) = oneshot::channel();
    if state.send(Command::Discover(options, tx)).await.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match rx.await {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(message)) => (StatusCode::CONFLICT, message).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn topology(State(state): State<ApiState>, Query(params): Query<TopologyParams>) -> Response {
    let (tx, rx) = oneshot::channel();
    if state.send(Command::Topology(tx)).await.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match rx.await {
        Ok(Some((view, gml))) => {
            if params.format.as_deref() == Some("gml") {
                ([(header::CONTENT_TYPE, "text/plain")], gml).into_response()
            } else {
                Json(view).into_response()
            }
        }
        Ok(None) => (StatusCode::NOT_FOUND, "no topology discovered yet").into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn stats(State(state): State<ApiState>) -> Response {
    let (tx, rx) = oneshot::channel();
    if state.send(Command::Stats(tx)).await.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match rx.await {
        Ok(view) => Json(view).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

// ========== daemon ==========

/// Spawns a thread forwarding the notifications of kirad about the changes of its routing
/// state: of the contacts, the buckets and the underlay.
///
/// After (re)subscribing, the current state follows: everything may have changed while not
/// subscribed.
///
/// The subscription of zlink isn't [Send], so it runs on a thread with its own
/// single-threaded runtime.
fn subscribe(address: String, events: mpsc::UnboundedSender<RoutingTableEvent>) {
    std::thread::Builder::new()
        .name("kirad monitor".to_string())
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime of the subscription to kirad")
                .block_on(monitor(address, events));
        })
        .expect("spawning the subscription to kirad");
}

/// Forwards the notifications of kirad until `events` is closed.
async fn monitor(address: String, events: mpsc::UnboundedSender<RoutingTableEvent>) {
    loop {
        let mut kirad = connect_kirad(&address).await;
        let notifications = match kirad
            .monitor_routing_table(true, MonitorSelection::ALL)
            .await
        {
            Ok(notifications) => notifications,
            Err(e) => {
                tracing::warn!(error = %e, "subscribing to kirad failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let mut notifications = std::pin::pin!(notifications);
        while let Some(notification) = notifications.next().await {
            match notification {
                Ok(event) => {
                    if events.send(event).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "subscription to kirad ended");
                    break;
                }
            }
        }
    }
}

fn flush(kelly: &mut Kelly, socket: &UdpSocket, addressing: &Addressing) {
    while let Some(transmit) = kelly.poll_transmit() {
        let destination = addressing.socket_address(transmit.destination);
        let bytes = transmit.envelope.encode();
        // UDP: sending fails, e.g., without a route, which is like a lost packet
        if let Err(e) = socket.try_send_to(&bytes, destination) {
            tracing::debug!(%destination, error = %e, "sending failed");
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();

    let mut kirad = connect_kirad(&args.kirad).await;
    // kirad answers late while it is busy, e.g., during its startup
    let info = loop {
        match ask(kirad.node_info()).await {
            Ok(info) => break info,
            Err(e) => {
                tracing::warn!(error = %e, "reading the node info failed, retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                kirad = connect_kirad(&args.kirad).await;
            }
        }
    };
    if !info.key_routing {
        // the queries to KeyIPs are dropped by nodes without key routes
        tracing::error!(
            "kirad runs without key-based routing (--no-key-routing), \
             which KeLLy needs on all nodes"
        );
        std::process::exit(1);
    }
    let (root, node_ip_prefix, key_ip_prefix) = (info.id, info.node_ip_prefix, info.key_ip_prefix);
    let addressing = Addressing {
        node_ip_prefix,
        key_ip_prefix,
        port: args.port,
    };
    tracing::info!(%root, %node_ip_prefix, %key_ip_prefix, "connected to kirad");

    let socket = UdpSocket::bind(SocketAddr::from((Ipv6Addr::UNSPECIFIED, args.port)))
        .await
        .expect("binding the UDP socket");
    enlarge_receive_buffer(&socket);

    let config = Config {
        query_timeout: Duration::from_millis(args.query_timeout_ms),
        max_parallel_walks: args.max_parallel_walks,
        max_outstanding_queries: args.max_outstanding_queries,
        rediscovery: (args.rediscovery_secs > 0)
            .then(|| Duration::from_secs(args.rediscovery_secs)),
        ..Default::default()
    };
    // kirad answers late while it is busy, e.g., during its startup
    let table = loop {
        match ask(kirad.routing_table()).await {
            Ok(view) => break TableInfo::new(&view),
            Err(e) => {
                tracing::warn!(error = %e, "reading the routing table failed, retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                kirad = connect_kirad(&args.kirad).await;
            }
        }
    };
    let (neighbors, state_seq_nr) = loop {
        match neighbors(&mut kirad).await {
            Ok(neighbors) => break neighbors,
            Err(e) => {
                tracing::warn!(error = %e, "reading the underlay neighbors failed, retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
                kirad = connect_kirad(&args.kirad).await;
            }
        }
    };
    let mut kelly = Kelly::new(
        config,
        table,
        neighbors.clone(),
        state_seq_nr,
        Instant::now(),
    );

    let (events_tx, mut events) = mpsc::unbounded_channel();
    subscribe(args.kirad.clone(), events_tx);

    let (commands_tx, mut commands) = mpsc::channel(8);
    let app = Router::new()
        .route("/", get(gui))
        .route("/kelly/discover", post(discover))
        .route("/kelly/topology", get(topology))
        .route("/kelly/stats", get(stats))
        .with_state(Arc::new(commands_tx));
    let listener = tokio::net::TcpListener::bind(args.api)
        .await
        .expect("binding the API");
    tokio::spawn(async move { axum::serve(listener, app).await });
    tracing::info!(api = %args.api, port = args.port, "kellyd running");

    let mut buffer = vec![0u8; MAX_DATAGRAM];
    let mut reader = StateReader {
        kirad,
        kirad_address: args.kirad.clone(),
        table_at: None,
        table_read: None,
        neighbors: (neighbors.clone(), state_seq_nr),
    };
    let mut waiting: Vec<oneshot::Sender<Result<TopologyView, String>>> = Vec::new();
    let far_future = tokio::time::Instant::now() + Duration::from_secs(3600 * 24 * 365);

    loop {
        flush(&mut kelly, &socket, &addressing);
        if !waiting.is_empty() && !kelly.discovering() {
            for reply in waiting.drain(..) {
                let view = kelly
                    .result()
                    .map(|result| {
                        TopologyView::new(
                            root,
                            node_ip_prefix,
                            result,
                            kelly.monitor_stats().clone(),
                        )
                    })
                    .ok_or_else(|| "discovery failed".to_string());
                let _ = reply.send(view);
            }
        }
        let timer = kelly
            .poll_timeout()
            .map_or(far_future, tokio::time::Instant::from_std);
        let table_due = reader.table_at.unwrap_or(far_future);

        tokio::select! {
            received = socket.recv_from(&mut buffer) => {
                match received {
                    Ok((length, from)) => match Envelope::decode(&buffer[..length]) {
                        Ok(envelope) => {
                            if matches!(envelope.message, Message::QueryReq { .. }) {
                                reader.read_changes(&mut kelly).await;
                            }
                            kelly.handle_message(envelope, Instant::now());
                        }
                        Err(e) => tracing::debug!(%from, error = %e, "invalid message"),
                    },
                    Err(e) => tracing::warn!(error = %e, "receiving failed"),
                }
            }
            Some(event) = events.recv() => reader.changed(event, &mut kelly),
            Some(command) = commands.recv() => match command {
                Command::Discover(options, reply) => {
                    reader.read_changes(&mut kelly).await;
                    match kelly.start_discovery(options, Instant::now()) {
                        Ok(()) => waiting.push(reply),
                        Err(e) => { let _ = reply.send(Err(e.to_string())); }
                    }
                }
                Command::Topology(reply) => {
                    let _ = reply.send(kelly.result().map(|result| {
                        (
                            TopologyView::new(root, node_ip_prefix, result, kelly.monitor_stats().clone()),
                            result.topology.to_gml(),
                        )
                    }));
                }
                Command::Stats(reply) => {
                    let _ = reply.send(StatsView {
                        root: root.to_string(),
                        node_ip_prefix: node_ip_prefix.to_string(),
                        discovering: kelly.discovering(),
                        discovery: kelly.result().map(|result| result.stats.clone()),
                        monitoring: kelly.monitor_stats().clone(),
                        monitors: kelly.monitors(),
                        known_params: kelly.known_params().count(),
                        range_contacts: kelly.table().known_in_range().count(),
                    });
                }
            },
            () = sleep_until(timer) => kelly.handle_timeout(Instant::now()),
            () = sleep_until(table_due) => reader.read_table(&mut kelly).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_read_soon_while_kirad_answers_at_once() {
        let read = tokio::time::Instant::now();
        assert_eq!(table_refresh_deadline(read, None), read + REFRESH_DELAY);
        let now = read + Duration::from_millis(100);
        let quick = Some((read, Duration::from_millis(5)));
        assert_eq!(table_refresh_deadline(now, quick), now + REFRESH_DELAY);
    }

    #[test]
    fn a_busy_kirad_is_asked_less_often() {
        let read = tokio::time::Instant::now();
        let now = read + Duration::from_secs(2);
        let slow = Some((read, Duration::from_millis(300)));
        assert_eq!(
            table_refresh_deadline(now, slow),
            read + Duration::from_secs(6)
        );
        let lagging = Some((read, Duration::from_secs(3)));
        assert_eq!(
            table_refresh_deadline(now, lagging),
            read + MAX_TABLE_REFRESH_INTERVAL
        );
    }
}
