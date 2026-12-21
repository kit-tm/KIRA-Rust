//! The sync exchange between holders (docs/dht-proto.md, Section 12.1): sending a Sync,
//! merging a received one, pulling the values it lacks and acknowledging it.

use std::{
    collections::BTreeSet,
    net::Ipv6Addr,
};

use super::{
    Dht,
    Purpose,
};
use crate::{
    key::KeyId,
    rpc::{
        self,
        List,
        Origin,
        PullReq,
        PulledRsp,
        RpcError,
        SyncContent,
        SyncReq,
        WireDigest,
        WireUnit,
        WireUnitValue,
        received_entry,
        wire_digests,
        wire_units,
    },
    transport::RpcFailure,
    units::{
        SyncEntry,
        Units,
    },
};

/// Budget for the units of one Sync or Pulled datagram, below
/// [MAX_DATAGRAM](crate::rpc::MAX_DATAGRAM).
const SYNC_BUDGET: usize = 48 * 1024;

/// What a Sync carries of the units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    /// Their metadata; the receiver pulls the values it lacks.
    Digest,
    /// Their values.
    Values,
}

/// The acknowledgement a received Sync asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Acknowledge {
    pub(super) to: Ipv6Addr,
    pub(super) nonce: u64,
}

impl Dht {
    /// Merges a received Sync and pulls the values this node needs from its sender.
    ///
    /// A Sync asking for an acknowledgement is acknowledged once this node holds the units
    /// it takes: right away, or after pulling the values it lacks. A one-way Sync of a peer
    /// carrying older revisions than this node holds is answered with a one-way digest of
    /// them, which the peer pulls.
    pub(super) fn synced(&mut self, request: SyncReq, acknowledge: Option<Acknowledge>) {
        let sender = self.sender(&request.key, &request.origin.id);
        let outcome = received_entry(request.entry_type, request.content)
            .map(|entry| self.store.merge(request.key, entry, sender, self.now))
            .unwrap_or_default();
        match (outcome.needed, acknowledge) {
            (Some(needed), _) => self.pull(request.origin, request.key, needed, acknowledge),
            (None, Some(acknowledge)) => self.acknowledge(acknowledge),
            (None, None) => {}
        }
        // a holder that never receives what the root replicates, e.g. a replica by its own
        // view only, learns of the newer revision when it syncs its own
        if let (Some(outdated), None) = (outcome.outdated, acknowledge) {
            tracing::debug!(to = %request.origin.address, key = %request.key, "Syncing back a newer revision");
            self.sync_one_way(request.origin.address, request.key, &outdated);
        }
        if let Some(units) = outcome.taken {
            self.obtained(request.origin, request.key, &units, request.acknowledge);
        }
    }

    /// This node took the values of `units` of `key` from `from`: a dislodged entry drains
    /// again, a draining one restarts its handover, and a replica forwards them if they
    /// came by an `acknowledged` Sync: a seeding, handover or forward, whose sender took
    /// this node for the root.
    ///
    /// Values it already held end the chain of syncs here, and so do values of one-way
    /// syncs: their senders aren't looking for the root.
    fn obtained(&mut self, from: Origin, key: KeyId, units: &Units, acknowledged: bool) {
        self.obtained_values(key);
        if acknowledged {
            self.forward_received(from, key, units);
        }
    }

    /// Answers a Pull with the needed units of the entry, as many as fit into one
    /// datagram.
    pub(super) fn pulled(&self, request: PullReq) -> rpc::Response {
        let key = request.key;
        let Some(needed) = request.needed() else {
            return rpc::Response::Error(RpcError::Invalid);
        };
        let Some(entry) = self.store.sync_entry(&key, &needed, self.now) else {
            return rpc::Response::Error(RpcError::NotFound);
        };
        let (entry_type, units) = wire_units(entry);
        rpc::Response::Pulled(PulledRsp {
            entry_type,
            units: List(
                chunks(units, unit_size)
                    .into_iter()
                    .next()
                    .unwrap_or_default(),
            ),
        })
    }

    /// Sends a one-way digest of the `units` of `key` to `to`, which pulls the values it
    /// needs.
    pub(super) fn sync_one_way(&mut self, to: Ipv6Addr, key: KeyId, units: &Units) {
        for request in self.syncs(key, units, Form::Digest, false) {
            if let Err(e) = self.transport.notify(to, request) {
                tracing::warn!(%to, %key, error = %e, "Sync failed");
            }
        }
    }

    /// Sends the acknowledgement a Sync asked for.
    fn acknowledge(&mut self, acknowledge: Acknowledge) {
        self.respond_to(acknowledge.to, acknowledge.nonce, rpc::Response::SyncAck);
    }

    /// The Syncs carrying the `units` of `key` in `form`, one per datagram.
    ///
    /// Empty without kirad or without a live entry.
    pub(super) fn syncs(
        &self,
        key: KeyId,
        units: &Units,
        form: Form,
        acknowledge: bool,
    ) -> Vec<rpc::Request> {
        let Some(origin) = self.origin() else {
            return Vec::new();
        };
        let Some(entry) = self.store.sync_entry(&key, units, self.now) else {
            return Vec::new();
        };
        let (entry_type, units) = wire_units(entry);
        let contents: Vec<SyncContent> = match form {
            Form::Digest => chunks(wire_digests(units), digest_size)
                .into_iter()
                .map(|chunk| SyncContent::Digest(List(chunk)))
                .collect(),
            Form::Values => chunks(units, unit_size)
                .into_iter()
                .map(|chunk| SyncContent::Values(List(chunk)))
                .collect(),
        };
        contents
            .into_iter()
            .map(|content| {
                rpc::Request::Sync(SyncReq {
                    origin,
                    key,
                    entry_type,
                    acknowledge,
                    content,
                })
            })
            .collect()
    }

    /// Pulls the `needed` units of `key` from `from`, the sender of a Sync, and merges
    /// them.
    ///
    /// A response holds as many units as fit into one datagram, so the remaining pairs are
    /// pulled again as long as some arrive ([Dht::pull_done]).
    pub(super) fn pull(
        &mut self,
        from: Origin,
        key: KeyId,
        needed: Units,
        acknowledge: Option<Acknowledge>,
    ) {
        let Some(origin) = self.origin() else {
            return;
        };
        let request = rpc::Request::Pull(PullReq {
            origin,
            key,
            needed: PullReq::wire_needed(needed.clone()),
        });
        let purpose = Purpose::Pull {
            from,
            key,
            needed,
            acknowledge,
        };
        if let Err(e) = self.request_direct(from.address, request, purpose) {
            tracing::debug!(to = %from.address, %key, error = %e, "Pull failed");
        }
    }

    /// Merges the values of a Pull and pulls the remaining ones.
    ///
    /// The Sync the pull is for is acknowledged once all needed units arrived.
    pub(super) fn pull_done(
        &mut self,
        from: Origin,
        key: KeyId,
        needed: Units,
        acknowledge: Option<Acknowledge>,
        result: Result<rpc::Response, RpcFailure>,
    ) {
        let response = match result {
            Ok(rpc::Response::Pulled(response)) => response,
            Ok(other) => {
                tracing::debug!(%key, ?other, "Pull not answered with values");
                return;
            }
            Err(e) => {
                tracing::debug!(to = %from.address, %key, error = %e, "Pull failed");
                return;
            }
        };
        let Some(entry) = received_entry(response.entry_type, SyncContent::Values(response.units))
        else {
            return;
        };
        let received: BTreeSet<String> = match &entry {
            SyncEntry::Dictionary(pairs) => pairs.keys().cloned().collect(),
            SyncEntry::Single(_) | SyncEntry::Array(_) => BTreeSet::new(),
        };
        let sender = self.sender(&key, &from.id);
        if let Some(units) = self.store.merge(key, entry, sender, self.now).taken {
            self.obtained(from, key, &units, acknowledge.is_some());
        }
        let complete = match needed {
            Units::Pairs(ids) if !received.is_empty() => {
                let remaining: BTreeSet<String> = ids.difference(&received).cloned().collect();
                let complete = remaining.is_empty();
                if !complete {
                    self.pull(from, key, Units::Pairs(remaining), acknowledge);
                }
                complete
            }
            // no progress ends the pull
            Units::Pairs(_) => false,
            // Single and Array entries are one unit
            Units::All => true,
        };
        if complete && let Some(acknowledge) = acknowledge {
            self.acknowledge(acknowledge);
        }
    }
}

/// Splits `items` into chunks that fit into one sync datagram, by their `size`.
pub(super) fn chunks<T>(items: Vec<T>, size: impl Fn(&T) -> usize) -> Vec<Vec<T>> {
    let mut chunks = vec![Vec::new()];
    let mut total = 0;
    for item in items {
        let item_size = size(&item);
        let chunk = chunks.last_mut().expect("never empty");
        if !chunk.is_empty() && total + item_size > SYNC_BUDGET {
            chunks.push(Vec::new());
            total = 0;
        }
        total += item_size;
        chunks.last_mut().expect("never empty").push(item);
    }
    chunks.retain(|chunk| !chunk.is_empty());
    chunks
}

/// Size of the metadata and key of a unit on the wire with its length fields, generously.
fn digest_size(digest: &WireDigest) -> usize {
    96 + digest.key.0.as_ref().map_or(0, |key| key.0.len())
}

/// Size of a unit with its value on the wire, generously.
pub(super) fn unit_size(unit: &WireUnit) -> usize {
    digest_size(&unit.digest)
        + match &unit.value {
            WireUnitValue::Bytes(value) => value.0.len(),
            WireUnitValue::Array(elements) => elements
                .0
                .iter()
                .map(|element| 6 + element.value.0.len())
                .sum(),
        }
}
