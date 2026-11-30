//! Sets of ranges in the ID space, used to track which parts of it are discovered.

use std::collections::BTreeMap;

use kira_r2kad::domain::{
    KeySubnet,
    NodeId,
};

/// Number of identifiers in the ID space.
pub const ID_SPACE: u128 = 1 << NodeId::BITS;

/// The inclusive range of identifiers of the subnet.
pub fn range_of(subnet: &KeySubnet) -> (u128, u128) {
    (u128::from(subnet.first()), u128::from(subnet.last()))
}

/// A set of identifiers, stored as disjoint, non-adjacent inclusive ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntervalSet {
    /// first -> last of each range
    ranges: BTreeMap<u128, u128>,
}

impl IntervalSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the inclusive range `[first, last]`.
    pub fn insert(&mut self, mut first: u128, mut last: u128) {
        debug_assert!(first <= last && last < ID_SPACE);
        // merge with an overlapping or adjacent range starting before
        if let Some((&start, &end)) = self.ranges.range(..=first).next_back()
            && end.saturating_add(1) >= first
        {
            first = start;
            last = last.max(end);
        }
        // merge with the following overlapping or adjacent ranges
        let following: Vec<_> = self
            .ranges
            .range(first..=last.saturating_add(1))
            .map(|(&start, &end)| (start, end))
            .collect();
        for (start, end) in following {
            self.ranges.remove(&start);
            last = last.max(end);
        }
        self.ranges.insert(first, last);
    }

    /// Adds all identifiers of the subnet.
    pub fn insert_subnet(&mut self, subnet: &KeySubnet) {
        let (first, last) = range_of(subnet);
        self.insert(first, last);
    }

    /// Returns if the identifier is in the set.
    pub fn contains(&self, id: u128) -> bool {
        self.ranges
            .range(..=id)
            .next_back()
            .is_some_and(|(_, &end)| id <= end)
    }

    /// Returns if all identifiers of `[first, last]` are in the set.
    pub fn covers(&self, first: u128, last: u128) -> bool {
        self.ranges
            .range(..=first)
            .next_back()
            .is_some_and(|(_, &end)| last <= end)
    }

    /// Returns the lowest identifier of `[first, last]` that is not in the set.
    pub fn first_gap(&self, first: u128, last: u128) -> Option<u128> {
        let mut candidate = first;
        if let Some((_, &end)) = self.ranges.range(..=candidate).next_back()
            && end >= candidate
        {
            candidate = end.checked_add(1)?;
        }
        (candidate <= last).then_some(candidate)
    }

    /// The gaps (not contained ranges) within `[first, last]`.
    pub fn gaps(&self, first: u128, last: u128) -> Vec<(u128, u128)> {
        let mut gaps = Vec::new();
        let mut cursor = first;
        while let Some(gap) = self.first_gap(cursor, last) {
            let end = self
                .ranges
                .range(gap..)
                .next()
                .map_or(last, |(&start, _)| (start - 1).min(last));
            gaps.push((gap, end));
            match end.checked_add(1) {
                Some(next) if next <= last => cursor = next,
                _ => break,
            }
        }
        gaps
    }

    /// Returns if the set contains all identifiers.
    pub fn is_complete(&self) -> bool {
        self.covers(0, ID_SPACE - 1)
    }

    /// The disjoint ranges in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = (u128, u128)> + '_ {
        self.ranges.iter().map(|(&first, &last)| (first, last))
    }

    /// Number of disjoint ranges.
    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }
}

/// Splits the inclusive range into the minimal list of subnets covering it exactly.
pub fn subnets_of(first: u128, last: u128) -> Vec<KeySubnet> {
    let mut subnets = Vec::new();
    let mut start = first;
    loop {
        // the largest aligned block starting at `start` that fits
        let mut length = NodeId::BITS;
        while length > 0 {
            let size = 1u128 << (NodeId::BITS - (length - 1));
            if !start.is_multiple_of(size) || start + size - 1 > last {
                break;
            }
            length -= 1;
        }
        let size = 1u128 << (NodeId::BITS - length);
        subnets.push(KeySubnet::new(NodeId::from(start), length));
        match (start + size - 1).cmp(&last) {
            std::cmp::Ordering::Less => start += size,
            _ => break,
        }
    }
    subnets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_merge_overlapping_and_adjacent_ranges() {
        let mut set = IntervalSet::new();
        set.insert(10, 20);
        set.insert(30, 40);
        assert_eq!(set.len(), 2);
        set.insert(21, 29);
        assert_eq!(set.len(), 1);
        assert!(set.covers(10, 40));
        set.insert(5, 12);
        set.insert(35, 50);
        assert!(set.covers(5, 50));
        assert!(!set.contains(4));
        assert!(!set.contains(51));
        set.insert(60, 70);
        set.insert(0, 100);
        assert_eq!(set.len(), 1);
        assert!(set.covers(0, 100));
    }

    #[test]
    fn gaps_are_found() {
        let mut set = IntervalSet::new();
        set.insert(10, 20);
        set.insert(30, 40);
        assert_eq!(set.first_gap(0, 100), Some(0));
        assert_eq!(set.first_gap(10, 100), Some(21));
        assert_eq!(set.first_gap(10, 20), None);
        assert_eq!(set.gaps(0, 100), vec![(0, 9), (21, 29), (41, 100)]);
        assert_eq!(set.gaps(15, 35), vec![(21, 29)]);
        assert!(!set.is_complete());
        set.insert(0, ID_SPACE - 1);
        assert!(set.is_complete());
        assert_eq!(set.first_gap(0, ID_SPACE - 1), None);
    }

    #[test]
    fn ranges_split_into_subnets() {
        let subnets = subnets_of(0, ID_SPACE - 1);
        assert_eq!(subnets, vec![KeySubnet::ALL]);
        let subnets = subnets_of(1, 6);
        let covered: u128 = subnets.iter().map(KeySubnet::size).sum();
        assert_eq!(covered, 6);
        let mut set = IntervalSet::new();
        for subnet in &subnets {
            set.insert_subnet(subnet);
        }
        assert!(set.covers(1, 6));
        assert!(!set.contains(0) && !set.contains(7));
    }
}
