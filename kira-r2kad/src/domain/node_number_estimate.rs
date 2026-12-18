use crate::domain::NodeId;

const ROLLING_ESTIMATES: usize = 2;
const MAX_ADDITIONS: u128 = 10000; // up to 14 bit

#[derive(Debug)]

pub struct NodeNumberEstimate {
    active_estimation_index: usize,
    distance_sum: [u128; ROLLING_ESTIMATES],
    num_contacts_sum: [u128; ROLLING_ESTIMATES],
}

impl NodeNumberEstimate {
    pub fn new() -> Self {
        NodeNumberEstimate {
            active_estimation_index: 0,
            distance_sum: [0u128; ROLLING_ESTIMATES],
            num_contacts_sum: [0u128; ROLLING_ESTIMATES],
        }
    }

    /// function to update the rolling estimate
    /// the assumption is that closest_contacts are sorted by XOR distance to target
    pub fn update_nodenumber_estimate(&mut self, target: &NodeId, closest_contacts: &[NodeId]) {
        if closest_contacts.is_empty() {
            return;
        }
        // the idea is that we switch between two estimations to avoid overrunning the u128
        // and also to cover changes in the number of nodes over time
        let next_index = (self.active_estimation_index + 1) % ROLLING_ESTIMATES;
        // at roughly 1% error, switch over to other estimation and reset
        // with roughly 5 requests/s you reach 10000 after 50s with k=40
        if self.num_contacts_sum[self.active_estimation_index] > MAX_ADDITIONS {
            self.distance_sum[self.active_estimation_index] = 0;
            self.num_contacts_sum[self.active_estimation_index] = 0;
            self.active_estimation_index = next_index;
        }

        // NOTE the addition may panic if the NodeId size is chosen to be closer to 128 bit and MAX_ADDITIONS is still large
        self.distance_sum[self.active_estimation_index] = self.distance_sum
            [self.active_estimation_index]
            .strict_add(u128::from(target ^ closest_contacts.last().unwrap()));
        self.num_contacts_sum[self.active_estimation_index] += closest_contacts.len() as u128;

        // start to update new estimate if we reached roughly 2% error
        if self.num_contacts_sum[self.active_estimation_index] > MAX_ADDITIONS / 2 {
            self.distance_sum[next_index] = self.distance_sum[self.active_estimation_index]
                .strict_add(u128::from(target ^ closest_contacts.last().unwrap()));
            self.num_contacts_sum[next_index] += closest_contacts.len() as u128;
        }
    }

    // may returned None if nothing has been collected yet
    pub fn get_current_nodenumber_estimate(&self) -> Option<u128> {
        (self.num_contacts_sum[self.active_estimation_index] * u128::from(NodeId::MAX))
            .checked_div(self.distance_sum[self.active_estimation_index])
    }
}

impl Default for NodeNumberEstimate {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NodeId,
        NodeNumberEstimate,
    };

    fn get_k_closest_to(contacts: &[NodeId], target: &NodeId, k: usize) -> Vec<NodeId> {
        let mut result = contacts.to_vec();
        result.sort_unstable_by(|a, b| target.cmp_by_xor(a, b));
        result.truncate(k);
        result
    }

    fn net_test(n: u64) -> NodeNumberEstimate {
        let mut n_est = NodeNumberEstimate::new();
        let mut net = Vec::new();
        for _i in 0..n {
            net.push(NodeId::random());
        }

        // Error is 1/sqrt(5000-1) = 1.4%
        for _k in 0..250 {
            let target = NodeId::random();
            n_est.update_nodenumber_estimate(&target, &get_k_closest_to(&net, &target, 20));
        }
        //print!("Estimate: {}",n_est.get_current_nodenumber_estimate());
        n_est
    }

    #[test]
    fn n_estimation() {
        let n_estimate = net_test(5000).get_current_nodenumber_estimate().unwrap();
        // NOTE this test may actually fail in very rare cases. Expected error is below 1.5%, but here we use 5%
        assert!((4750..=5250).contains(&n_estimate));
    }
}
