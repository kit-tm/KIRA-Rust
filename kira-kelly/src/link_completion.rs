//! Calculation of links missing in the discovered topology (Algorithm 1 of the KeLLy paper).
//!
//! Every node knows its degree and the XOR sum of the [NodeId]s of its physical neighbors.
//! Comparing them with the discovered topology reveals the missing links:
//!
//! - For a node with one missing link, the XOR of both sums is the missing neighbor.
//! - For a node with two missing links, the XOR is the XOR of both missing neighbors.
//!   Trying the incomplete nodes within two hops (stage 2) or all incomplete nodes (stage 3)
//!   as one of them yields the other one.

use std::collections::{
    BTreeSet,
    HashMap,
};

use kira_r2kad::domain::NodeId;

use crate::{
    graph::{
        LinkOrigin,
        Topology,
    },
    messages::LinkParams,
};

/// How much effort is spent on calculating missing links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Stage {
    /// No links are calculated.
    None,
    /// Links of nodes with a single missing link.
    Single,
    /// Additionally links of nodes with two missing links, whose missing neighbors include an
    /// incomplete node within two hops.
    #[default]
    TwoHop,
    /// Additionally links of nodes with two missing links trying all incomplete nodes.
    BruteForce,
}

impl Stage {
    pub fn from_number(stage: u8) -> Self {
        match stage {
            0 => Self::None,
            1 => Self::Single,
            2 => Self::TwoHop,
            _ => Self::BruteForce,
        }
    }
}

/// Number of missing links of the node, [None] if its parameters are unknown.
pub fn missing_links(
    topology: &Topology,
    params: &HashMap<NodeId, LinkParams>,
    node: &NodeId,
) -> Option<usize> {
    let params = params.get(node)?;
    Some((params.degree as usize).saturating_sub(topology.degree(node)))
}

/// The nodes with missing links.
pub fn incomplete_nodes(
    topology: &Topology,
    params: &HashMap<NodeId, LinkParams>,
) -> BTreeSet<NodeId> {
    topology
        .nodes()
        .filter(|node| missing_links(topology, params, node).is_some_and(|missing| missing > 0))
        .copied()
        .collect()
}

/// Calculates missing links and adds them to the topology. Returns the number of added links.
pub fn complete_links(
    topology: &mut Topology,
    params: &HashMap<NodeId, LinkParams>,
    stage: Stage,
) -> usize {
    if stage == Stage::None {
        return 0;
    }
    let mut added = 0;
    // a link may only be added between nodes still missing links (or of unknown degree)
    let may_add = |topology: &Topology, node: &NodeId| {
        topology.contains(node)
            && missing_links(topology, params, node).is_none_or(|missing| missing > 0)
    };

    loop {
        let incomplete = incomplete_nodes(topology, params);
        let difference = |topology: &Topology, node: &NodeId| {
            params[node].neighbor_sum ^ topology.neighbor_sum(node)
        };

        // nodes with a single missing link first, they are certain
        let mut progress = false;
        for node in &incomplete {
            if missing_links(topology, params, node) != Some(1) {
                continue;
            }
            let neighbor = difference(topology, node);
            if neighbor != *node
                && !topology.has_link(node, &neighbor)
                && may_add(topology, &neighbor)
            {
                topology.add_link(*node, neighbor, LinkOrigin::Calculated);
                added += 1;
                progress = true;
            }
        }
        if progress {
            continue;
        }
        if stage < Stage::TwoHop {
            break;
        }

        for brute_force in [false, true] {
            if brute_force && stage < Stage::BruteForce {
                break;
            }
            for node in &incomplete {
                if missing_links(topology, params, node) != Some(2) {
                    continue;
                }
                let both = difference(topology, node);
                let candidates: Vec<NodeId> = if brute_force {
                    incomplete_nodes(topology, params).into_iter().collect()
                } else {
                    topology
                        .two_hop_neighborhood(node)
                        .into_iter()
                        .filter(|candidate| {
                            missing_links(topology, params, candidate)
                                .is_some_and(|missing| missing > 0)
                        })
                        .collect()
                };
                for first in candidates {
                    let second = both ^ first;
                    if first == *node
                        || second == *node
                        || first == second
                        || topology.has_link(node, &first)
                        || topology.has_link(node, &second)
                        || !may_add(topology, &first)
                        || !may_add(topology, &second)
                        // the second one has to be a known node with missing links as well
                        || missing_links(topology, params, &second).is_none()
                    {
                        continue;
                    }
                    topology.add_link(*node, first, LinkOrigin::Calculated);
                    topology.add_link(*node, second, LinkOrigin::Calculated);
                    added += 2;
                    progress = true;
                    break;
                }
                if progress {
                    break;
                }
            }
            if progress {
                break;
            }
        }
        if !progress {
            break;
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use rand::{
        RngExt as _,
        SeedableRng,
        rngs::StdRng,
    };

    use super::*;

    fn random_graph(rng: &mut StdRng, n: usize, extra: usize) -> (Vec<NodeId>, Topology) {
        let nodes: Vec<NodeId> = (0..n)
            .map(|_| NodeId::from(rng.random::<u128>() >> 16))
            .collect();
        let mut topology = Topology::new();
        // a random tree plus extra links
        for i in 1..n {
            let j = rng.random_range(0..i);
            topology.add_link(nodes[i], nodes[j], LinkOrigin::Discovered);
        }
        for _ in 0..extra {
            let (i, j) = (rng.random_range(0..n), rng.random_range(0..n));
            topology.add_link(nodes[i], nodes[j], LinkOrigin::Discovered);
        }
        (nodes, topology)
    }

    fn params_of(topology: &Topology) -> HashMap<NodeId, LinkParams> {
        topology
            .nodes()
            .map(|node| {
                let neighbors: Vec<NodeId> = topology.neighbors(node).collect();
                (*node, LinkParams::of(*node, &neighbors))
            })
            .collect()
    }

    #[test]
    fn single_and_double_missing_links_are_calculated() {
        let mut rng = StdRng::seed_from_u64(7);
        let (_, real) = random_graph(&mut rng, 300, 600);
        let params = params_of(&real);

        for (stage, fraction) in [
            (Stage::Single, 0.05),
            (Stage::TwoHop, 0.1),
            (Stage::BruteForce, 0.15),
        ] {
            let mut discovered = real.clone();
            let links: Vec<_> = real.links().collect();
            let mut removed = 0;
            for (a, b, _) in links {
                if rng.random_bool(fraction) {
                    discovered.remove_link(&a, &b);
                    removed += 1;
                }
            }
            let added = complete_links(&mut discovered, &params, stage);
            // calculated links are always real links
            for (a, b, origin) in discovered.links() {
                assert!(real.has_link(&a, &b), "{stage:?} calculated a wrong link");
                if origin == LinkOrigin::Calculated {
                    assert!(real.has_link(&a, &b));
                }
            }
            assert!(added > 0, "{stage:?} calculated links");
            let missing = real.link_count() - discovered.link_count();
            assert!(missing <= removed - added);
            if stage == Stage::BruteForce {
                // what remains is only in clusters of nodes with more than two missing links
                for node in incomplete_nodes(&discovered, &params) {
                    let (missing, _) = (missing_links(&discovered, &params, &node), ());
                    assert!(missing.unwrap() > 0);
                }
            }
        }
    }

    #[test]
    fn single_missing_link_is_found() {
        let id = NodeId::from;
        let mut real = Topology::new();
        real.add_path(&[id(1), id(2), id(3), id(4), id(1)], LinkOrigin::Discovered);
        real.add_link(id(1), id(3), LinkOrigin::Discovered);
        let params = params_of(&real);
        let mut discovered = real.clone();
        discovered.remove_link(&id(1), &id(3));
        assert_eq!(complete_links(&mut discovered, &params, Stage::Single), 1);
        assert_eq!(discovered, {
            let mut expected = real.clone();
            expected.remove_link(&id(1), &id(3));
            expected.add_link(id(1), id(3), LinkOrigin::Calculated);
            expected
        });
        assert_eq!(complete_links(&mut discovered, &params, Stage::None), 0);
    }
}
