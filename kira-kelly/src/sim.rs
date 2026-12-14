//! In-process simulation of a network of KeLLy instances for tests.
//!
//! Every node gets the routing table of a converged KIRA network: Kademlia buckets with the
//! nodes of the shortest paths, the underlay neighbors as protected contacts. Messages to
//! KeyIPs are delivered to the owner of the key, as KIRA's key-based routing does.

use std::{
    cmp::Reverse,
    collections::{
        BTreeMap,
        BTreeSet,
        BinaryHeap,
        HashMap,
        VecDeque,
    },
    time::{
        Duration,
        Instant,
    },
};

use kira_r2kad::domain::{
    NodeId,
    key_owner,
    key_routing::{
        bucket_subnet,
        shared_prefix_length,
    },
    northbound::{
        BucketView,
        ContactView,
        RoutingTableView,
        SubnetView,
    },
};
use rand::{
    RngExt as _,
    SeedableRng,
    rngs::StdRng,
};

use crate::{
    Config,
    Destination,
    Kelly,
    graph::{
        LinkOrigin,
        Topology,
    },
    messages::Envelope,
    table::TableInfo,
};

const LATENCY: Duration = Duration::from_millis(5);

/// Random connected graphs.
pub fn random_graph(rng: &mut StdRng, n: usize, extra_links: usize) -> Topology {
    let nodes: Vec<NodeId> = (0..n)
        .map(|_| NodeId::from(rng.random::<u128>() >> 16))
        .collect();
    let mut topology = Topology::new();
    for node in &nodes {
        topology.add_node(*node);
    }
    // preferential attachment yields hubs like in power-law topologies
    let mut endpoints = vec![nodes[0]];
    for node in nodes.iter().skip(1) {
        let other = endpoints[rng.random_range(0..endpoints.len())];
        topology.add_link(*node, other, LinkOrigin::Discovered);
        endpoints.extend([*node, other]);
    }
    for _ in 0..extra_links {
        let a = endpoints[rng.random_range(0..endpoints.len())];
        let b = nodes[rng.random_range(0..n)];
        topology.add_link(a, b, LinkOrigin::Discovered);
    }
    topology
}

/// A grid of `width` x `height` nodes.
pub fn grid(rng: &mut StdRng, width: usize, height: usize) -> Topology {
    let ids: Vec<NodeId> = (0..width * height)
        .map(|_| NodeId::from(rng.random::<u128>() >> 16))
        .collect();
    let mut topology = Topology::new();
    for y in 0..height {
        for x in 0..width {
            let node = ids[y * width + x];
            topology.add_node(node);
            if x + 1 < width {
                topology.add_link(node, ids[y * width + x + 1], LinkOrigin::Discovered);
            }
            if y + 1 < height {
                topology.add_link(node, ids[(y + 1) * width + x], LinkOrigin::Discovered);
            }
        }
    }
    topology
}

/// Shortest paths from the root to all nodes (BFS, without the root).
fn shortest_paths(topology: &Topology, root: NodeId) -> HashMap<NodeId, Vec<NodeId>> {
    let mut parents: HashMap<NodeId, NodeId> = HashMap::new();
    let mut queue = VecDeque::from([root]);
    parents.insert(root, root);
    while let Some(node) = queue.pop_front() {
        for neighbor in topology.neighbors(&node) {
            if let std::collections::hash_map::Entry::Vacant(entry) = parents.entry(neighbor) {
                entry.insert(node);
                queue.push_back(neighbor);
            }
        }
    }
    parents
        .keys()
        .filter(|node| **node != root)
        .map(|node| {
            let mut path = vec![*node];
            let mut current = *node;
            while parents[&current] != root {
                current = parents[&current];
                path.push(current);
            }
            path.reverse();
            (*node, path)
        })
        .collect()
}

/// The routing table of a converged KIRA network with bucket size `k`.
pub fn routing_table(topology: &Topology, root: NodeId, k: usize) -> RoutingTableView {
    let paths = shortest_paths(topology, root);
    let others: Vec<NodeId> = paths.keys().copied().collect();
    let last = (0..NodeId::BITS)
        .find(|length| {
            others
                .iter()
                .filter(|node| shared_prefix_length(&root, node) >= *length)
                .count()
                <= k
        })
        .expect("the last bucket fits");
    let contact = |node: &NodeId| ContactView {
        id: *node,
        valid: true,
        uln: paths[node].len() == 1,
        path: paths[node].clone(),
    };
    let mut in_buckets = Vec::new();
    let buckets = (0..=last)
        .map(|index| {
            let mut members: Vec<&NodeId> = others
                .iter()
                .filter(|node| {
                    let shared = shared_prefix_length(&root, node);
                    if index == last {
                        shared >= last
                    } else {
                        shared == index
                    }
                })
                // underlay neighbors are kept besides the buckets
                .filter(|node| paths[node].len() > 1)
                .collect();
            // proximity neighbor selection
            members.sort_by_key(|node| (paths[node].len(), **node));
            members.truncate(k);
            in_buckets.extend(members.iter().map(|node| **node));
            BucketView {
                index: index as usize,
                ranges: vec![SubnetView::from(bucket_subnet(&root, index, last))],
                full: members.len() == k,
                contacts: members.into_iter().map(contact).collect(),
            }
        })
        .collect();
    let protected = topology
        .neighbors(&root)
        .map(|node| contact(&node))
        .collect();
    RoutingTableView {
        root,
        bucket_size: k,
        buckets,
        protected,
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Delivery {
    at: Instant,
    order: u64,
    to: NodeId,
    payload: Vec<u8>,
}

/// A simulated network of KeLLy instances.
pub struct Network {
    pub real: Topology,
    pub nodes: BTreeMap<NodeId, Kelly>,
    k: usize,
    now: Instant,
    queue: BinaryHeap<Reverse<Delivery>>,
    order: u64,
    pub delivered: usize,
    /// Messages sent before this time are lost, like in a data plane that isn't ready yet.
    lost_until: Option<Instant>,
    /// Nodes whose messages are lost, e.g., as their kellyd hangs.
    silent: BTreeSet<NodeId>,
}

impl Network {
    pub fn new(real: Topology, k: usize, config: Config) -> Self {
        let now = Instant::now();
        let nodes = real
            .nodes()
            .map(|node| {
                let table = TableInfo::new(&routing_table(&real, *node, k));
                let neighbors = real.neighbors(node).collect();
                (*node, Kelly::new(config.clone(), table, neighbors, 1, now))
            })
            .collect();
        Self {
            real,
            nodes,
            k,
            now,
            queue: BinaryHeap::new(),
            order: 0,
            delivered: 0,
            lost_until: None,
            silent: BTreeSet::new(),
        }
    }

    pub fn now(&self) -> Instant {
        self.now
    }

    /// Loses all messages sent before the time.
    pub fn lose_messages_until(&mut self, until: Instant) {
        self.lost_until = Some(until);
    }

    /// Loses all messages the node sends from now on.
    pub fn silence(&mut self, node: NodeId) {
        self.silent.insert(node);
    }

    fn collect_transmits(&mut self) {
        let all: Vec<NodeId> = self.nodes.keys().copied().collect();
        for (from, node) in &mut self.nodes {
            while let Some(transmit) = node.poll_transmit() {
                if self.silent.contains(from) {
                    continue;
                }
                let to = match transmit.destination {
                    Destination::Node(to) => to,
                    Destination::Key(key) => key_owner(&key, &all).expect("network not empty"),
                };
                if !self.real.contains(&to) || self.lost_until.is_some_and(|until| self.now < until)
                {
                    continue;
                }
                self.order += 1;
                self.queue.push(Reverse(Delivery {
                    at: self.now + LATENCY,
                    order: self.order,
                    to,
                    payload: transmit.envelope.encode(),
                }));
            }
        }
    }

    /// Runs the network for the duration.
    pub fn run(&mut self, duration: Duration) {
        let end = self.now + duration;
        loop {
            self.collect_transmits();
            let next_message = self.queue.peek().map(|Reverse(delivery)| delivery.at);
            let next_timer = self.nodes.values().filter_map(Kelly::poll_timeout).min();
            let Some(next) = [next_message, next_timer].into_iter().flatten().min() else {
                break;
            };
            if next > end {
                break;
            }
            self.now = next;
            while let Some(Reverse(delivery)) = self.queue.peek() {
                if delivery.at > self.now {
                    break;
                }
                let Reverse(delivery) = self.queue.pop().expect("peeked");
                let envelope = Envelope::decode(&delivery.payload).expect("valid message");
                if let Some(node) = self.nodes.get_mut(&delivery.to) {
                    self.delivered += 1;
                    node.handle_message(envelope, self.now);
                }
            }
            for node in self.nodes.values_mut() {
                node.handle_timeout(self.now);
            }
        }
        self.now = end;
    }

    /// Runs the network until the node finished its discovery.
    pub fn run_discovery(&mut self, node: NodeId) {
        for _ in 0..600 {
            self.run(Duration::from_millis(100));
            if !self.nodes[&node].discovering() {
                return;
            }
        }
        panic!("discovery didn't finish");
    }

    /// Removes or adds a link and updates the routing tables and neighbors.
    pub fn change_link(&mut self, a: NodeId, b: NodeId, up: bool) {
        if up {
            self.real.add_link(a, b, LinkOrigin::Discovered);
        } else {
            self.real.remove_link(&a, &b);
        }
        let now = self.now;
        let nodes: Vec<NodeId> = self.nodes.keys().copied().collect();
        for node in nodes {
            let table = TableInfo::new(&routing_table(&self.real, node, self.k));
            let neighbors = self.real.neighbors(&node).collect();
            let kelly = self.nodes.get_mut(&node).expect("node exists");
            kelly.update_table(table, now);
            // KIRA increases the state sequence number with every change of the neighbors
            let state_seq_nr = kelly.params().version + 1;
            kelly.update_neighbors(neighbors, state_seq_nr, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DiscoveryOptions,
        link_completion::Stage,
        messages::{
            LinkParams,
            Message,
        },
    };

    fn discover(
        real: Topology,
        k: usize,
        options: DiscoveryOptions,
        seed: u64,
    ) -> (Network, NodeId) {
        let mut rng = StdRng::seed_from_u64(seed);
        let nodes: Vec<NodeId> = real.nodes().copied().collect();
        let requester = nodes[rng.random_range(0..nodes.len())];
        let mut network = Network::new(real, k, Config::default());
        // the link parameters spread first
        network.run(Duration::from_secs(1));
        let now = network.now();
        network
            .nodes
            .get_mut(&requester)
            .unwrap()
            .start_discovery(options, now)
            .unwrap();
        network.run_discovery(requester);
        (network, requester)
    }

    fn check(network: &Network, requester: NodeId, k: usize, all_links: bool) -> f64 {
        let result = network.nodes[&requester]
            .result()
            .expect("discovery finished");
        let real = &network.real;
        assert!(result.all_nodes(), "uncovered: {:?}", result.uncovered);
        let discovered: Vec<_> = result.topology.nodes().copied().collect();
        let expected: Vec<_> = real.nodes().copied().collect();
        assert_eq!(discovered, expected, "all nodes found");
        for (a, b, origin) in result.topology.links() {
            assert!(
                real.has_link(&a, &b),
                "{origin:?} link {a}-{b} doesn't exist"
            );
        }
        if all_links {
            assert_eq!(
                result.topology.link_count(),
                real.link_count(),
                "all links found"
            );
        }
        let ratio = result.stats.queried_nodes as f64 / real.node_count() as f64;
        // the query ratio is about 1/(2k-2), allow for half-full buckets
        assert!(
            ratio <= 3.0 / (2 * k - 2) as f64 + 0.02,
            "query ratio {ratio} too high for k={k}: {:?}",
            result.stats
        );
        ratio
    }

    #[test]
    fn discovers_all_nodes_of_random_networks() {
        for (n, k, seed) in [(50, 3, 1), (300, 3, 2), (300, 20, 3), (1000, 20, 4)] {
            let mut rng = StdRng::seed_from_u64(seed);
            let real = random_graph(&mut rng, n, n);
            // the walk alone, without queries for missing links
            let options = DiscoveryOptions {
                stage: Stage::None,
                requery_rounds: 0,
                ..Default::default()
            };
            let (network, requester) = discover(real, k, options, seed);
            let ratio = check(&network, requester, k, false);
            let result = network.nodes[&requester].result().unwrap();
            println!(
                "n={n} k={k}: query ratio {ratio:.3}, links {}/{}, {:?}",
                result.topology.link_count(),
                network.real.link_count(),
                result.stats
            );
        }
    }

    #[test]
    fn link_parameters_of_the_node_itself_replace_known_ones() {
        let mut rng = StdRng::seed_from_u64(10);
        let real = random_graph(&mut rng, 20, 20);
        let mut network = Network::new(real, 3, Config::default());
        let nodes: Vec<NodeId> = network.real.nodes().copied().collect();
        let (receiver, sender) = (nodes[0], nodes[1]);
        let now = network.now();
        let info = |neighbors: &[NodeId], version: u32| {
            Envelope::new(
                sender,
                Message::NeighborInfo {
                    params: LinkParams::of(sender, neighbors).with_version(version),
                    monitors: vec![],
                },
            )
        };
        let node = network.nodes.get_mut(&receiver).unwrap();
        node.handle_message(info(&nodes[2..5], 7), now);
        // after a restart, KIRA's state sequence number of the sender starts again
        node.handle_message(info(&nodes[2..4], 1), now);
        let known = node
            .known_params()
            .find(|params| params.node == sender)
            .unwrap();
        assert_eq!((known.degree, known.version), (2, 1));
        // the acknowledgments name the received versions
        let acks: Vec<u32> = std::iter::from_fn(|| node.poll_transmit())
            .filter_map(|transmit| match transmit.envelope.message {
                Message::NeighborInfoAck { version } => Some(version),
                _ => None,
            })
            .collect();
        assert_eq!(acks, [7, 1]);
    }

    #[test]
    fn link_parameters_lost_at_start_are_sent_again() {
        let mut rng = StdRng::seed_from_u64(9);
        let real = random_graph(&mut rng, 300, 300);
        let nodes: Vec<NodeId> = real.nodes().copied().collect();
        let requester = nodes[rng.random_range(0..nodes.len())];
        let config = Config::default();
        let mut network = Network::new(real, 20, config.clone());
        // the data plane of KIRA isn't ready for the first messages after the start
        network.lose_messages_until(network.now() + Duration::from_secs(3));
        // the last retry is sent long before the first refresh
        let retries: Duration = (0..config.info_retries)
            .map(|attempt| config.info_retry * 2u32.pow(attempt))
            .sum();
        assert!(retries < config.info_refresh);
        network.run(retries + Duration::from_secs(1));

        let options = DiscoveryOptions {
            stage: Stage::BruteForce,
            requery_rounds: 0,
            monitor: false,
        };
        let now = network.now();
        network
            .nodes
            .get_mut(&requester)
            .unwrap()
            .start_discovery(options, now)
            .unwrap();
        network.run_discovery(requester);
        check(&network, requester, 20, true);
        let result = network.nodes[&requester].result().unwrap();
        assert!(result.stats.calculated_links > 0, "links calculated");
    }

    #[test]
    fn discovery_finds_everything_with_one_query_at_a_time() {
        let mut rng = StdRng::seed_from_u64(9);
        let real = random_graph(&mut rng, 300, 300);
        let nodes: Vec<NodeId> = real.nodes().copied().collect();
        let requester = nodes[rng.random_range(0..nodes.len())];
        let config = Config {
            max_outstanding_queries: 1,
            ..Config::default()
        };
        let mut network = Network::new(real, 20, config);
        network.run(Duration::from_secs(1));
        let now = network.now();
        network
            .nodes
            .get_mut(&requester)
            .unwrap()
            .start_discovery(DiscoveryOptions::default(), now)
            .unwrap();
        network.run_discovery(requester);
        check(&network, requester, 20, true);
    }

    #[test]
    fn link_completion_finds_all_links() {
        for (real, k, seed) in [
            (random_graph(&mut StdRng::seed_from_u64(5), 300, 300), 20, 5),
            (grid(&mut StdRng::seed_from_u64(6), 15, 15), 3, 6),
        ] {
            let options = DiscoveryOptions {
                stage: Stage::BruteForce,
                requery_rounds: 5,
                monitor: false,
            };
            let (network, requester) = discover(real, k, options, seed);
            check(&network, requester, k, true);
        }
    }

    #[test]
    fn default_discovery_queries_nodes_until_all_links_are_found() {
        for (real, k, seed) in [
            (
                random_graph(&mut StdRng::seed_from_u64(11), 300, 600),
                20,
                11,
            ),
            (
                random_graph(&mut StdRng::seed_from_u64(12), 300, 600),
                3,
                12,
            ),
            (grid(&mut StdRng::seed_from_u64(13), 15, 15), 3, 13),
        ] {
            let (network, requester) = discover(real, k, DiscoveryOptions::default(), seed);
            let result = network.nodes[&requester].result().unwrap();
            println!("k={k}: {:?}", result.stats);
            assert_eq!(result.incomplete_nodes, 0, "{:?}", result.stats);
            assert_eq!(result.unverified_nodes, 0, "{:?}", result.stats);
            check(&network, requester, k, true);
        }
    }

    #[test]
    fn requeries_end_if_nodes_with_missing_links_dont_answer() {
        let mut rng = StdRng::seed_from_u64(14);
        let real = random_graph(&mut rng, 200, 400);
        let nodes: Vec<NodeId> = real.nodes().copied().collect();
        let requester = nodes[rng.random_range(0..nodes.len())];
        let mut network = Network::new(real, 3, Config::default());
        network.run(Duration::from_secs(1));
        // the link parameters of the silent nodes are known, but they don't answer queries
        let silent: Vec<NodeId> = nodes
            .iter()
            .filter(|node| **node != requester)
            .take(5)
            .copied()
            .collect();
        for node in &silent {
            network.silence(*node);
        }
        let now = network.now();
        let options = DiscoveryOptions {
            stage: Stage::BruteForce,
            ..Default::default()
        };
        network
            .nodes
            .get_mut(&requester)
            .unwrap()
            .start_discovery(options, now)
            .unwrap();
        network.run_discovery(requester);
        let result = network.nodes[&requester].result().unwrap();
        println!("{:?}", result.stats);
        // every node is asked once at most
        assert!(result.stats.requeries <= nodes.len(), "{:?}", result.stats);
        assert!(result.stats.requery_rounds > 0, "{:?}", result.stats);
    }

    #[test]
    fn monitor_follows_topology_changes() {
        let mut rng = StdRng::seed_from_u64(8);
        let real = random_graph(&mut rng, 200, 200);
        let options = DiscoveryOptions {
            stage: Stage::BruteForce,
            requery_rounds: 5,
            monitor: true,
        };
        let (mut network, requester) = discover(real, 3, options, 8);
        check(&network, requester, 3, true);

        // a link fails and a new one appears
        let links: Vec<_> = network.real.links().collect();
        let (a, b, _) = links[rng.random_range(0..links.len())];
        network.change_link(a, b, false);
        let nodes: Vec<NodeId> = network.real.nodes().copied().collect();
        let (c, d) = loop {
            let (c, d) = (
                nodes[rng.random_range(0..nodes.len())],
                nodes[rng.random_range(0..nodes.len())],
            );
            if c != d && !network.real.has_link(&c, &d) {
                break (c, d);
            }
        };
        network.change_link(c, d, true);
        network.run(Duration::from_secs(2));

        let result = network.nodes[&requester].result().unwrap();
        assert!(!result.topology.has_link(&a, &b), "failed link removed");
        assert!(result.topology.has_link(&c, &d), "new link added");
        assert_eq!(result.topology.link_count(), network.real.link_count());
        assert!(network.nodes[&requester].monitor_stats().updates >= 4);

        // the registrations survive the lease refresh
        network.run(Duration::from_secs(120));
        network.change_link(a, b, true);
        network.run(Duration::from_secs(2));
        let result = network.nodes[&requester].result().unwrap();
        assert!(result.topology.has_link(&a, &b), "link restored");
    }
}
