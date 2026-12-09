//! Sans-I/O implementation of KeLLy.
//!
//! [Kelly] reacts to received messages, changes of the local routing state and timeouts and
//! produces messages to send ([Transmit]). The driver (e.g., `kellyd`) does the I/O and provides
//! the time, see [Kelly::poll_transmit] and [Kelly::poll_timeout].

use std::{
    collections::{
        BTreeMap,
        BTreeSet,
        HashMap,
        VecDeque,
    },
    time::{
        Duration,
        Instant,
    },
};

use kira_r2kad::domain::{
    KeySubnet,
    NodeId,
    key_routing::shared_prefix_length,
};
use serde::Serialize;

use crate::{
    graph::{
        LinkOrigin,
        Topology,
    },
    id_space::{
        ID_SPACE,
        IntervalSet,
        subnets_of,
    },
    link_completion::{
        self,
        Stage,
    },
    messages::{
        Envelope,
        LinkParams,
        Message,
        QueryAnswer,
    },
    table::TableInfo,
};

/// Configuration of [Kelly].
#[derive(Debug, Clone)]
pub struct Config {
    /// Time to wait for the (complete) answer to a query.
    pub query_timeout: Duration,
    /// How often a query is sent again before its part of the ID space is given up.
    pub query_retries: u32,
    /// Maximum number of ID space walks in parallel.
    pub max_parallel_walks: usize,
    /// Maximum number of queries waiting for their answer at a time; further queries wait
    /// until one is answered or given up.
    ///
    /// The answers are routing tables of several datagrams each: with all walks starting at
    /// once, they overflowed the receive buffer of the socket, and the retries, all due at
    /// the same time, again.
    pub max_outstanding_queries: usize,
    /// Interval of sending the own link parameters to the nodes in the discovery range.
    pub info_refresh: Duration,
    /// Time to wait for the acknowledgment of the link parameters before sending them again,
    /// doubled after every attempt.
    pub info_retry: Duration,
    /// How often unacknowledged link parameters are sent again before waiting for the next
    /// refresh.
    pub info_retries: u32,
    /// Delay to collect changes before sending link parameters and topology updates.
    pub debounce: Duration,
    /// Time to wait for the acknowledgment of a topology update by the relay.
    pub update_ack_timeout: Duration,
    /// Lifetime of the registration of a monitor at a relay.
    pub monitor_lease: Duration,
    /// Interval of rediscovering the topology while monitoring, [None] to never rediscover.
    pub rediscovery: Option<Duration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            query_timeout: Duration::from_millis(1500),
            query_retries: 3,
            max_parallel_walks: 64,
            max_outstanding_queries: 16,
            info_refresh: Duration::from_secs(30),
            info_retry: Duration::from_secs(1),
            info_retries: 4,
            debounce: Duration::from_millis(200),
            update_ack_timeout: Duration::from_secs(1),
            monitor_lease: Duration::from_secs(60),
            rediscovery: None,
        }
    }
}

/// Where a message is sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Destination {
    /// The owner of the key (KeyIP).
    Key(NodeId),
    /// Exactly the node (NodeIP).
    Node(NodeId),
}

/// A message to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transmit {
    pub destination: Destination,
    pub envelope: Envelope,
}

/// Options of a topology discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryOptions {
    /// How much effort is spent to calculate missing links.
    pub stage: Stage,
    /// Maximum number of rounds of additional queries to the nodes whose links are still
    /// missing after the link completion, [UNTIL_COMPLETE] by default.
    pub requery_rounds: u32,
    /// Whether to keep the topology up to date with topology updates afterwards.
    pub monitor: bool,
}

/// Re-query the nodes with missing links until no node is left to query.
pub const UNTIL_COMPLETE: u32 = u32::MAX;

/// Part of the nodes with missing links queried per re-query round (1/4).
const REQUERY_SHARE: usize = 4;

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            stage: Stage::TwoHop,
            requery_rounds: UNTIL_COMPLETE,
            monitor: false,
        }
    }
}

/// Statistics of a discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DiscoveryStats {
    /// Queries sent, including repetitions.
    pub queries_sent: usize,
    /// Nodes whose routing tables were received.
    pub queried_nodes: usize,
    /// Bytes of the received answers.
    pub answer_bytes: usize,
    /// Maximum number of sequential queries of an ID space walk.
    pub iterations: usize,
    /// Number of parallel ID space walks.
    pub walks: usize,
    /// Links calculated from the link parameters.
    pub calculated_links: usize,
    /// Queries sent to nodes with missing links.
    pub requeries: usize,
    /// Rounds of queries to nodes with missing links.
    pub requery_rounds: u32,
    /// Duration of the discovery in milliseconds.
    pub duration_ms: u128,
}

/// The result of a discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryResult {
    pub topology: Topology,
    /// Parts of the ID space that could not be discovered.
    pub uncovered: Vec<KeySubnet>,
    /// Number of nodes with links still missing according to their link parameters.
    pub incomplete_nodes: usize,
    /// Number of nodes neither queried nor of known link parameters, whose links therefore
    /// can't be checked.
    pub unverified_nodes: usize,
    /// Nodes whose routing tables were received, in the ID space walk or re-queried.
    pub queried: BTreeSet<NodeId>,
    /// Nodes queried for their missing links, whether they answered or not.
    pub requeried: BTreeSet<NodeId>,
    pub stats: DiscoveryStats,
}

impl DiscoveryResult {
    /// Whether all nodes are guaranteed to be discovered.
    pub fn all_nodes(&self) -> bool {
        self.uncovered.is_empty()
    }
}

/// Error when starting a discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display, derive_more::Error)]
#[display("a discovery is already running")]
pub struct DiscoveryRunning;

/// Statistics of the monitoring.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MonitorStats {
    /// Relays the node is registered at.
    pub relays: usize,
    /// Topology updates received.
    pub updates: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Timer {
    Query(u64),
    InfoRefresh,
    SendInfo,
    /// Sends the link parameters to the node again unless they were acknowledged since the
    /// attempt.
    InfoRetry(NodeId, u32),
    SendUpdate,
    UpdateAck(u64),
    LeaseRefresh,
    Rediscover,
}

#[derive(Debug)]
struct Section {
    first: u128,
    last: u128,
    query: Option<u64>,
    sequential: usize,
    done: bool,
}

#[derive(Debug)]
struct PendingQuery {
    target: NodeId,
    section: Option<usize>,
    attempts: u32,
    answer: QueryAnswer,
    parts: Option<u16>,
    received: BTreeSet<u16>,
    responder: Option<NodeId>,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    Walk,
    Requery(u32),
}

#[derive(Debug)]
struct Discovery {
    options: DiscoveryOptions,
    started: Instant,
    phase: Phase,
    sections: Vec<Section>,
    covered: IntervalSet,
    uncovered: IntervalSet,
    queries: HashMap<u64, PendingQuery>,
    /// The queries sent and waiting for their answer.
    in_flight: BTreeSet<u64>,
    /// The queries not sent yet, see [Config::max_outstanding_queries].
    waiting: VecDeque<u64>,
    topology: Topology,
    params: HashMap<NodeId, LinkParams>,
    queried: BTreeSet<NodeId>,
    /// Nodes queried for their missing links, whether they answered or not.
    requeried: BTreeSet<NodeId>,
    relays: BTreeSet<NodeId>,
    stats: DiscoveryStats,
}

/// Link parameters sent to a node without acknowledgment yet.
#[derive(Debug)]
struct UnackedInfo {
    /// The version last sent.
    version: u32,
    /// Number of the last attempt, starting at 0.
    attempt: u32,
}

#[derive(Debug)]
struct PendingUpdate {
    seq: u64,
    neighbors: Vec<NodeId>,
    relays: Vec<NodeId>,
    next_relay: usize,
}

/// The KeLLy protocol instance of a node.
#[derive(Debug)]
pub struct Kelly {
    config: Config,
    now: Instant,
    table: TableInfo,
    neighbors: Vec<NodeId>,
    outbox: VecDeque<Transmit>,
    timers: BTreeMap<(Instant, u64), Timer>,
    timer_counter: u64,
    scheduled_info: bool,
    scheduled_update: bool,

    // link parameters
    /// The state sequence number of the node, the version of its link parameters.
    info_version: u32,
    infos: HashMap<NodeId, (LinkParams, Instant)>,
    /// When the own link parameters were last sent to a node in reply to its ones.
    info_replies: HashMap<NodeId, Instant>,
    /// Nodes that haven't acknowledged the own link parameters yet.
    unacked_infos: HashMap<NodeId, UnackedInfo>,

    // topology updates
    update_seq: u64,
    pending_update: Option<PendingUpdate>,

    // relay
    /// Monitors registered at this node.
    monitors: HashMap<NodeId, Instant>,
    /// Monitors registered at nodes whose discovery range contains this node.
    learned_monitors: HashMap<NodeId, Instant>,

    // discovery and monitoring
    discovery: Option<Discovery>,
    result: Option<DiscoveryResult>,
    monitor_relays: BTreeSet<NodeId>,
    monitor_options: Option<DiscoveryOptions>,
    last_updates: HashMap<NodeId, u64>,
    monitor_stats: MonitorStats,
}

impl Kelly {
    /// Creates the instance of the node with the given routing table and underlay neighbors.
    ///
    /// `state_seq_nr` is the state sequence number of the node in KIRA, which versions its
    /// link parameters.
    pub fn new(
        config: Config,
        table: TableInfo,
        neighbors: Vec<NodeId>,
        state_seq_nr: u32,
        now: Instant,
    ) -> Self {
        let mut kelly = Self {
            config,
            now,
            table,
            neighbors,
            outbox: VecDeque::new(),
            timers: BTreeMap::new(),
            timer_counter: 0,
            scheduled_info: false,
            scheduled_update: false,
            info_version: state_seq_nr,
            infos: HashMap::new(),
            info_replies: HashMap::new(),
            unacked_infos: HashMap::new(),
            update_seq: (rand::random::<u32>() as u64) << 32,
            pending_update: None,
            monitors: HashMap::new(),
            learned_monitors: HashMap::new(),
            discovery: None,
            result: None,
            monitor_relays: BTreeSet::new(),
            monitor_options: None,
            last_updates: HashMap::new(),
            monitor_stats: MonitorStats::default(),
        };
        kelly.neighbors.sort();
        kelly.schedule(kelly.config.info_refresh, Timer::InfoRefresh);
        kelly.schedule_info();
        kelly
    }

    pub fn root(&self) -> NodeId {
        self.table.root
    }

    pub fn table(&self) -> &TableInfo {
        &self.table
    }

    /// The own link parameters.
    pub fn params(&self) -> LinkParams {
        LinkParams::of(self.root(), &self.neighbors).with_version(self.info_version)
    }

    /// The link parameters received from other nodes.
    pub fn known_params(&self) -> impl Iterator<Item = &LinkParams> {
        self.infos.values().map(|(params, _)| params)
    }

    /// The result of the last discovery, kept up to date while monitoring.
    pub fn result(&self) -> Option<&DiscoveryResult> {
        self.result.as_ref()
    }

    /// Whether a discovery is running.
    pub fn discovering(&self) -> bool {
        self.discovery.is_some()
    }

    pub fn monitor_stats(&self) -> &MonitorStats {
        &self.monitor_stats
    }

    /// Number of monitors registered at this node as relay.
    pub fn monitors(&self) -> usize {
        self.monitors.len()
    }

    /// The next message to send.
    pub fn poll_transmit(&mut self) -> Option<Transmit> {
        self.outbox.pop_front()
    }

    /// The time [handle_timeout](Self::handle_timeout) has to be called next.
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.timers.keys().next().map(|(deadline, _)| *deadline)
    }

    fn schedule(&mut self, delay: Duration, timer: Timer) {
        self.timer_counter += 1;
        self.timers
            .insert((self.now + delay, self.timer_counter), timer);
    }

    fn cancel(&mut self, timer: &Timer) {
        self.timers.retain(|_, scheduled| scheduled != timer);
    }

    fn send(&mut self, destination: Destination, message: Message) {
        self.outbox.push_back(Transmit {
            destination,
            envelope: Envelope::new(self.root(), message),
        });
    }

    // ========== local state ==========

    /// Updates the routing table of the node.
    pub fn update_table(&mut self, table: TableInfo, now: Instant) {
        self.now = now;
        let before: BTreeSet<NodeId> = self.table.known_in_range().copied().collect();
        self.table = table;
        // new nodes in the discovery range learn the link parameters right away
        let new: Vec<NodeId> = self
            .table
            .known_in_range()
            .filter(|node| !before.contains(node))
            .copied()
            .collect();
        let info = self.info_message();
        for node in new {
            self.send_info(node, info.clone());
        }
    }

    /// Updates the underlay neighbors of the node.
    ///
    /// `state_seq_nr` is the state sequence number of the node in KIRA with these neighbors.
    pub fn update_neighbors(
        &mut self,
        mut neighbors: Vec<NodeId>,
        state_seq_nr: u32,
        now: Instant,
    ) {
        self.now = now;
        neighbors.sort();
        neighbors.dedup();
        if neighbors == self.neighbors {
            return;
        }
        self.neighbors = neighbors;
        self.info_version = state_seq_nr;
        self.schedule_info();
        if !self.scheduled_update {
            self.scheduled_update = true;
            self.schedule(self.config.debounce, Timer::SendUpdate);
        }
    }

    fn info_message(&mut self) -> Message {
        let now = self.now;
        self.monitors.retain(|_, expiry| *expiry > now);
        Message::NeighborInfo {
            params: self.params(),
            monitors: self
                .monitors
                .iter()
                .filter(|(monitor, _)| **monitor != self.root())
                .map(|(monitor, expiry)| {
                    (*monitor, expiry.duration_since(now).as_secs().max(1) as u32)
                })
                .collect(),
        }
    }

    fn schedule_info(&mut self) {
        if !self.scheduled_info {
            self.scheduled_info = true;
            self.schedule(self.config.debounce, Timer::SendInfo);
        }
    }

    /// Sends the link parameters to the node and sends them again if they aren't
    /// acknowledged.
    fn send_info(&mut self, node: NodeId, info: Message) {
        let Message::NeighborInfo { params, .. } = &info else {
            unreachable!("only link parameters are acknowledged");
        };
        self.unacked_infos.insert(
            node,
            UnackedInfo {
                version: params.version,
                attempt: 0,
            },
        );
        self.schedule(self.config.info_retry, Timer::InfoRetry(node, 0));
        self.send(Destination::Node(node), info);
    }

    fn on_info_retry(&mut self, node: NodeId, attempt: u32) {
        let Some(unacked) = self.unacked_infos.get_mut(&node) else {
            return;
        };
        if unacked.attempt != attempt {
            // sent again in the meantime
            return;
        }
        if attempt >= self.config.info_retries {
            // the next refresh tries again
            self.unacked_infos.remove(&node);
            return;
        }
        let attempt = attempt + 1;
        let info = self.info_message();
        let Message::NeighborInfo { params, .. } = &info else {
            unreachable!("info_message returns link parameters");
        };
        let version = params.version;
        let unacked = self.unacked_infos.get_mut(&node).expect("checked above");
        unacked.attempt = attempt;
        unacked.version = version;
        self.schedule(
            self.config.info_retry * 2u32.saturating_pow(attempt),
            Timer::InfoRetry(node, attempt),
        );
        self.send(Destination::Node(node), info);
    }

    fn send_info_to_range(&mut self) {
        let info = self.info_message();
        let recipients: Vec<NodeId> = self.table.known_in_range().copied().collect();
        for node in recipients {
            self.send_info(node, info.clone());
        }
    }

    fn send_update(&mut self) {
        let relays = self.table.relays();
        self.update_seq += 1;
        self.pending_update = Some(PendingUpdate {
            seq: self.update_seq,
            neighbors: self.neighbors.clone(),
            relays,
            next_relay: 0,
        });
        self.try_next_relay();
    }

    fn try_next_relay(&mut self) {
        let Some(update) = &mut self.pending_update else {
            return;
        };
        let Some(relay) = update.relays.get(update.next_relay).copied() else {
            self.pending_update = None;
            return;
        };
        update.next_relay += 1;
        let (seq, neighbors) = (update.seq, update.neighbors.clone());
        if relay == self.root() {
            // the node relays its own updates
            self.pending_update = None;
            self.relay_update(self.root(), seq, neighbors);
            return;
        }
        self.send(
            Destination::Node(relay),
            Message::TopologyUpdate { seq, neighbors },
        );
        self.schedule(self.config.update_ack_timeout, Timer::UpdateAck(seq));
    }

    fn relay_update(&mut self, origin: NodeId, seq: u64, neighbors: Vec<NodeId>) {
        let now = self.now;
        self.monitors.retain(|_, expiry| *expiry > now);
        self.learned_monitors.retain(|_, expiry| *expiry > now);
        let monitors: BTreeSet<NodeId> = self
            .monitors
            .keys()
            .chain(self.learned_monitors.keys())
            .copied()
            .collect();
        for monitor in monitors {
            if monitor == self.root() {
                self.apply_update(origin, seq, &neighbors);
            } else {
                self.send(
                    Destination::Node(monitor),
                    Message::TopologyNotify {
                        origin,
                        seq,
                        neighbors: neighbors.clone(),
                    },
                );
            }
        }
    }

    fn apply_update(&mut self, origin: NodeId, seq: u64, neighbors: &[NodeId]) {
        if self.last_updates.insert(origin, seq) == Some(seq) {
            return;
        }
        self.monitor_stats.updates += 1;
        let root = self.root();
        if let Some(result) = &mut self.result {
            result
                .topology
                .set_neighbors(origin, neighbors, LinkOrigin::Reported);
            result.topology.remove_isolated(&root);
        }
    }

    // ========== timers ==========

    /// Handles the timers due at `now`.
    pub fn handle_timeout(&mut self, now: Instant) {
        self.now = now;
        while let Some(entry) = self.timers.first_entry() {
            if entry.key().0 > now {
                break;
            }
            let timer = entry.remove();
            self.on_timer(timer);
        }
    }

    fn on_timer(&mut self, timer: Timer) {
        match timer {
            Timer::Query(query) => self.on_query_timeout(query),
            Timer::InfoRefresh => {
                self.schedule(self.config.info_refresh, Timer::InfoRefresh);
                let expiry = self.config.info_refresh * 3;
                let now = self.now;
                self.infos
                    .retain(|_, (_, received)| now.duration_since(*received) < expiry);
                self.info_replies
                    .retain(|_, sent| now.duration_since(*sent) < expiry);
                self.send_info_to_range();
            }
            Timer::SendInfo => {
                self.scheduled_info = false;
                self.send_info_to_range();
            }
            Timer::InfoRetry(node, attempt) => self.on_info_retry(node, attempt),
            Timer::SendUpdate => {
                self.scheduled_update = false;
                self.send_update();
            }
            Timer::UpdateAck(seq) => {
                if self
                    .pending_update
                    .as_ref()
                    .is_some_and(|update| update.seq == seq)
                {
                    self.try_next_relay();
                }
            }
            Timer::LeaseRefresh => {
                if !self.monitor_relays.is_empty() {
                    self.register_at_relays();
                }
            }
            Timer::Rediscover => {
                if let Some(options) = self.monitor_options
                    && self.discovery.is_none()
                {
                    let _ = self.start_discovery(options, self.now);
                }
            }
        }
    }

    // ========== messages ==========

    /// Handles a received message.
    pub fn handle_message(&mut self, envelope: Envelope, now: Instant) {
        self.now = now;
        let sender = envelope.sender;
        match envelope.message {
            Message::QueryReq { query, target } => self.answer_query(sender, query, target),
            part @ Message::QueryRsp { .. } => {
                let size = Envelope::new(sender, part.clone()).encode().len();
                self.on_query_part(sender, part, size);
            }
            Message::NeighborInfo { params, monitors } => {
                if params.node == sender {
                    self.send(
                        Destination::Node(sender),
                        Message::NeighborInfoAck {
                            version: params.version,
                        },
                    );
                    // the node knows its parameters best, also with a lower version after a
                    // restart
                    self.infos.insert(sender, (params, now));
                    // the sender reports the parameters of the nodes in its range, which
                    // needn't include the sender in the own range
                    let refresh = self.config.info_refresh;
                    let replied = self
                        .info_replies
                        .get(&sender)
                        .is_some_and(|at| now.duration_since(*at) < refresh);
                    if sender != self.root() && !replied && !self.table.in_range(&sender) {
                        self.info_replies.insert(sender, now);
                        let info = self.info_message();
                        self.send_info(sender, info);
                    }
                }
                for (monitor, remaining) in monitors {
                    let expiry = now + Duration::from_secs(remaining.into());
                    let known = self.learned_monitors.entry(monitor).or_insert(expiry);
                    *known = (*known).max(expiry);
                }
            }
            Message::MonitorRegister { lease_secs } => {
                let lease = Duration::from_secs(lease_secs.into());
                let new = self.monitors.insert(sender, now + lease).is_none();
                self.send(Destination::Node(sender), Message::MonitorAck);
                if new {
                    // the nodes in the range learn about the monitor
                    self.schedule_info();
                }
            }
            Message::NeighborInfoAck { version } => {
                if self
                    .unacked_infos
                    .get(&sender)
                    .is_some_and(|unacked| unacked.version <= version)
                {
                    self.unacked_infos.remove(&sender);
                }
            }
            Message::MonitorAck => {}
            Message::TopologyUpdate { seq, neighbors } => {
                self.send(
                    Destination::Node(sender),
                    Message::TopologyUpdateAck { seq },
                );
                self.relay_update(sender, seq, neighbors);
            }
            Message::TopologyUpdateAck { seq } => {
                if self
                    .pending_update
                    .as_ref()
                    .is_some_and(|update| update.seq == seq)
                {
                    self.pending_update = None;
                    self.cancel(&Timer::UpdateAck(seq));
                }
            }
            Message::TopologyNotify {
                origin,
                seq,
                neighbors,
            } => {
                // relays may be other nodes than the ones registered at
                if !self.monitor_relays.is_empty() {
                    self.apply_update(origin, seq, &neighbors);
                }
            }
        }
    }

    fn answer_query(&mut self, requester: NodeId, query: u64, target: NodeId) {
        let mut params = vec![self.params()];
        params.extend(
            self.infos
                .values()
                .map(|(params, _)| *params)
                .filter(|params| self.table.in_range(&params.node)),
        );
        let answer = QueryAnswer {
            owner: self.table.owns(&target),
            ranges: self.table.ranges.clone(),
            relays: self.table.relays(),
            paths: self.table.paths.clone(),
            params,
        };
        for part in answer.into_parts(self.root(), query) {
            self.send(Destination::Node(requester), part);
        }
    }

    // ========== discovery ==========

    /// Starts discovering the topology.
    pub fn start_discovery(
        &mut self,
        options: DiscoveryOptions,
        now: Instant,
    ) -> Result<(), DiscoveryRunning> {
        self.now = now;
        if self.discovery.is_some() {
            return Err(DiscoveryRunning);
        }

        // one walk per subnet of the size of the own block, as the discovery ranges of
        // other nodes have about the same size
        let max_bits = self.config.max_parallel_walks.max(1).ilog2() as u8;
        let bits = self.table.block.length().min(max_bits);
        let size = ID_SPACE >> bits;
        let sections = (0..1u128 << bits)
            .map(|index| Section {
                first: index * size,
                last: (index + 1) * size - 1,
                query: None,
                sequential: 0,
                done: false,
            })
            .collect::<Vec<_>>();

        let mut discovery = Discovery {
            options,
            started: now,
            phase: Phase::Walk,
            stats: DiscoveryStats {
                walks: sections.len(),
                ..Default::default()
            },
            sections,
            covered: IntervalSet::new(),
            uncovered: IntervalSet::new(),
            queries: HashMap::new(),
            in_flight: BTreeSet::new(),
            waiting: VecDeque::new(),
            topology: Topology::new(),
            params: HashMap::new(),
            queried: BTreeSet::new(),
            requeried: BTreeSet::new(),
            relays: BTreeSet::new(),
        };

        // the own routing table is the first answer
        let mut params = vec![self.params()];
        params.extend(
            self.infos
                .values()
                .map(|(params, _)| *params)
                .filter(|params| self.table.in_range(&params.node)),
        );
        let own = QueryAnswer {
            owner: false,
            ranges: self.table.ranges.clone(),
            relays: self.table.relays(),
            paths: self.table.paths.clone(),
            params,
        };
        discovery.topology.add_node(self.root());
        for neighbor in &self.neighbors {
            discovery
                .topology
                .add_link(self.root(), *neighbor, LinkOrigin::Discovered);
        }
        Self::process_answer(&mut discovery, self.root(), self.root(), own);
        self.discovery = Some(discovery);

        let sections = self.discovery.as_ref().map_or(0, |d| d.sections.len());
        for section in 0..sections {
            self.advance(section);
        }
        self.check_finished();
        Ok(())
    }

    fn process_answer(
        discovery: &mut Discovery,
        responder: NodeId,
        target: NodeId,
        answer: QueryAnswer,
    ) {
        for range in &answer.ranges {
            discovery.covered.insert_subnet(range);
        }
        // no node is closer to the target than its (XOR) owner, so no node shares a longer
        // prefix with it
        let shared = shared_prefix_length(&target, &responder);
        if answer.owner && shared < NodeId::BITS {
            discovery
                .covered
                .insert_subnet(&KeySubnet::new(target, shared + 1));
        }
        discovery.topology.add_node(responder);
        for path in &answer.paths {
            let mut full = Vec::with_capacity(path.len() + 1);
            full.push(responder);
            full.extend(path);
            discovery.topology.add_path(&full, LinkOrigin::Discovered);
        }
        // the answers may contain different versions of the parameters of a node: the newest
        // passed on by other nodes, but the responder's own ones in any case
        for params in answer.params {
            if params.node == responder {
                discovery.params.insert(params.node, params);
            } else {
                params.store_newest(&mut discovery.params);
            }
        }
        discovery.relays.extend(answer.relays);
        discovery.queried.insert(responder);
    }

    /// Queries the next part of the section, if the section isn't done yet.
    fn advance(&mut self, section_index: usize) {
        let Some(discovery) = &mut self.discovery else {
            return;
        };
        let section = &mut discovery.sections[section_index];
        if section.done || section.query.is_some() {
            return;
        }
        let Some(gap) = discovery.covered.first_gap(section.first, section.last) else {
            section.done = true;
            return;
        };
        section.sequential += 1;
        discovery.stats.iterations = discovery.stats.iterations.max(section.sequential);
        let target = NodeId::from(gap);
        let query = self.new_query(target, Some(section_index));
        if let Some(discovery) = &mut self.discovery {
            discovery.sections[section_index].query = Some(query);
        }
    }

    fn new_query(&mut self, target: NodeId, section: Option<usize>) -> u64 {
        let query = loop {
            let query = rand::random::<u64>();
            if self
                .discovery
                .as_ref()
                .is_none_or(|d| !d.queries.contains_key(&query))
            {
                break query;
            }
        };
        if let Some(discovery) = &mut self.discovery {
            discovery.queries.insert(
                query,
                PendingQuery {
                    target,
                    section,
                    attempts: 0,
                    answer: QueryAnswer::default(),
                    parts: None,
                    received: BTreeSet::new(),
                    responder: None,
                },
            );
        }
        self.send_query(query);
        query
    }

    fn send_query(&mut self, query: u64) {
        let limit = self.config.max_outstanding_queries.max(1);
        let Some(discovery) = &mut self.discovery else {
            return;
        };
        if !discovery.queries.contains_key(&query) {
            return;
        }
        // a retry keeps its place, a new query waits for one
        if !discovery.in_flight.contains(&query) {
            if discovery.in_flight.len() >= limit {
                discovery.waiting.push_back(query);
                return;
            }
            discovery.in_flight.insert(query);
        }
        let Some(pending) = discovery.queries.get_mut(&query) else {
            return;
        };
        pending.attempts += 1;
        pending.answer = QueryAnswer::default();
        pending.parts = None;
        pending.received.clear();
        pending.responder = None;
        let target = pending.target;
        discovery.stats.queries_sent += 1;
        self.send(
            Destination::Key(target),
            Message::QueryReq { query, target },
        );
        // up to half the timeout later, so that retries of queries sent together spread out
        let jitter = self
            .config
            .query_timeout
            .mul_f64(rand::random::<f64>() / 2.0);
        self.schedule(self.config.query_timeout + jitter, Timer::Query(query));
    }

    /// Frees the place of a query answered or given up for a waiting one.
    fn release(&mut self, query: u64) {
        let limit = self.config.max_outstanding_queries.max(1);
        if let Some(discovery) = &mut self.discovery {
            discovery.in_flight.remove(&query);
        }
        loop {
            let Some(discovery) = &mut self.discovery else {
                return;
            };
            if discovery.in_flight.len() >= limit {
                return;
            }
            let Some(next) = discovery.waiting.pop_front() else {
                return;
            };
            self.send_query(next);
        }
    }

    fn on_query_part(&mut self, responder: NodeId, part: Message, size: usize) {
        let Message::QueryRsp {
            query,
            part: number,
            parts,
            ..
        } = &part
        else {
            return;
        };
        let (query, number, parts) = (*query, *number, *parts);
        let Some(discovery) = &mut self.discovery else {
            return;
        };
        let Some(pending) = discovery.queries.get_mut(&query) else {
            return;
        };
        if pending.responder.is_some_and(|known| known != responder)
            || pending.parts.is_some_and(|known| known != parts)
            || !pending.received.insert(number)
        {
            return;
        }
        pending.responder = Some(responder);
        pending.parts = Some(parts);
        pending.answer.merge(part);
        discovery.stats.answer_bytes += size;
        if pending.received.len() < parts as usize {
            return;
        }

        let pending = discovery
            .queries
            .remove(&query)
            .expect("the query is pending");
        self.cancel(&Timer::Query(query));
        self.release(query);
        let Some(discovery) = &mut self.discovery else {
            return;
        };
        let target = pending.target;
        Self::process_answer(discovery, responder, target, pending.answer);
        discovery.stats.queried_nodes = discovery.queried.len();

        if let Some(section) = pending.section {
            discovery.sections[section].query = None;
            if !discovery.covered.contains(u128::from(target)) {
                // the answer doesn't cover the target, e.g., as the responder is not its owner
                if pending.attempts > self.config.query_retries {
                    Self::give_up(discovery, section, target);
                } else {
                    let query = self.new_query_with_attempts(target, section, pending.attempts);
                    if let Some(discovery) = &mut self.discovery {
                        discovery.sections[section].query = Some(query);
                    }
                    return;
                }
            }
            self.advance(section);
        }
        self.check_finished();
    }

    fn new_query_with_attempts(&mut self, target: NodeId, section: usize, attempts: u32) -> u64 {
        let query = self.new_query(target, Some(section));
        if let Some(pending) = self
            .discovery
            .as_mut()
            .and_then(|d| d.queries.get_mut(&query))
        {
            pending.attempts += attempts;
        }
        query
    }

    /// Gives up the rest of the section starting at the target.
    fn give_up(discovery: &mut Discovery, section: usize, target: NodeId) {
        let section = &mut discovery.sections[section];
        let first = u128::from(target);
        for (gap_first, gap_last) in discovery.covered.gaps(first, section.last) {
            discovery.uncovered.insert(gap_first, gap_last);
        }
        section.done = true;
        section.query = None;
    }

    fn on_query_timeout(&mut self, query: u64) {
        let Some(discovery) = &mut self.discovery else {
            return;
        };
        let Some(pending) = discovery.queries.get(&query) else {
            return;
        };
        if pending.attempts <= self.config.query_retries {
            self.send_query(query);
            return;
        }
        let pending = discovery.queries.remove(&query).expect("query is pending");
        if let Some(section) = pending.section {
            Self::give_up(discovery, section, pending.target);
        }
        self.release(query);
        self.check_finished();
    }

    fn check_finished(&mut self) {
        loop {
            let Some(discovery) = &mut self.discovery else {
                return;
            };
            if !discovery.queries.is_empty()
                || discovery.sections.iter().any(|section| !section.done)
            {
                return;
            }
            discovery.stats.calculated_links += link_completion::complete_links(
                &mut discovery.topology,
                &discovery.params,
                discovery.options.stage,
            );

            let round = match discovery.phase {
                Phase::Walk => 0,
                Phase::Requery(round) => round,
            };
            if round < discovery.options.requery_rounds {
                // query the nodes missing most links themselves and those of unknown
                // degree, whose links can't be checked; a node is asked once, so the
                // rounds end even if nodes don't answer
                let mut incomplete: Vec<(usize, NodeId)> = discovery
                    .topology
                    .nodes()
                    .filter(|node| {
                        !discovery.queried.contains(node) && !discovery.requeried.contains(node)
                    })
                    .filter_map(|node| {
                        match link_completion::missing_links(
                            &discovery.topology,
                            &discovery.params,
                            node,
                        ) {
                            Some(0) => None,
                            Some(missing) => Some((missing + 1, *node)),
                            None => Some((1, *node)),
                        }
                    })
                    .collect();
                incomplete.sort_by(|a, b| b.cmp(a));
                // each answer may let the link completion find the links of other nodes,
                // so only a part of the candidates is queried per round
                let tranche = incomplete
                    .len()
                    .div_ceil(REQUERY_SHARE)
                    .max(discovery.topology.node_count().div_ceil(400))
                    .max(1);
                incomplete.truncate(tranche);
                if !incomplete.is_empty() {
                    discovery.phase = Phase::Requery(round + 1);
                    discovery.stats.requery_rounds = round + 1;
                    discovery.stats.requeries += incomplete.len();
                    discovery
                        .requeried
                        .extend(incomplete.iter().map(|(_, node)| *node));
                    for (_, node) in incomplete {
                        self.new_query(node, None);
                    }
                    continue;
                }
            }
            self.finish();
            return;
        }
    }

    fn finish(&mut self) {
        let Some(discovery) = self.discovery.take() else {
            return;
        };
        let mut stats = discovery.stats;
        stats.queried_nodes = discovery.queried.len();
        stats.duration_ms = self.now.duration_since(discovery.started).as_millis();
        // ranges given up may have been covered by other walks afterwards
        let uncovered: Vec<KeySubnet> = discovery
            .uncovered
            .iter()
            .flat_map(|(first, last)| discovery.covered.gaps(first, last))
            .flat_map(|(first, last)| subnets_of(first, last))
            .collect();
        let incomplete_nodes =
            link_completion::incomplete_nodes(&discovery.topology, &discovery.params).len();
        let unverified_nodes = discovery
            .topology
            .nodes()
            .filter(|node| {
                !discovery.queried.contains(node) && !discovery.params.contains_key(node)
            })
            .count();
        tracing::info!(
            nodes = discovery.topology.node_count(),
            links = discovery.topology.link_count(),
            queried = stats.queried_nodes,
            iterations = stats.iterations,
            uncovered = uncovered.len(),
            "discovery finished"
        );
        self.result = Some(DiscoveryResult {
            topology: discovery.topology,
            uncovered,
            incomplete_nodes,
            unverified_nodes,
            queried: discovery.queried,
            requeried: discovery.requeried,
            stats,
        });
        self.last_updates.clear();

        if discovery.options.monitor {
            self.monitor_relays = discovery.relays;
            self.monitor_options = Some(discovery.options);
            self.monitor_stats.relays = self.monitor_relays.len();
            self.register_at_relays();
            if let Some(interval) = self.config.rediscovery {
                self.cancel(&Timer::Rediscover);
                self.schedule(interval, Timer::Rediscover);
            }
        }
    }

    fn register_at_relays(&mut self) {
        let lease_secs = self.config.monitor_lease.as_secs().max(1) as u32;
        let relays: Vec<NodeId> = self.monitor_relays.iter().copied().collect();
        for relay in relays {
            if relay == self.root() {
                let expiry = self.now + self.config.monitor_lease;
                self.monitors.insert(relay, expiry);
            } else {
                self.send(
                    Destination::Node(relay),
                    Message::MonitorRegister { lease_secs },
                );
            }
        }
        self.cancel(&Timer::LeaseRefresh);
        self.schedule(self.config.monitor_lease / 2, Timer::LeaseRefresh);
    }

    /// Stops monitoring the topology.
    pub fn stop_monitoring(&mut self) {
        self.monitor_relays.clear();
        self.monitor_options = None;
        self.monitor_stats = MonitorStats::default();
        self.cancel(&Timer::LeaseRefresh);
        self.cancel(&Timer::Rediscover);
    }
}
